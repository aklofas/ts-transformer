"""The HLS server's limits and its statistics through `tstrans.hls`.

A client that connects and sends nothing is an idle connection: at the cap
a newcomer takes its place, which the server counts. The tests drive that
over a real socket and read the counters back from the publisher and from
the handle `finish_serving()` returns.
"""

from __future__ import annotations

import socket
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

pytest.importorskip(
    "tstrans.hls",
    reason="tstrans.hls missing = under-built wheel (or --no-default-features build); investigate.",
    exc_type=ImportError,
)

from tstrans.exceptions import HlsError, HlsErrorKind
from tstrans.hls import HlsMode, HlsPublisher, HlsPublisherBuilder, HlsServerStats

TS_PACKET = b"\x47" + b"\x00" * 187


def _wait_until(cond, what: str, seconds: float = 10.0) -> None:
    deadline = time.monotonic() + seconds
    while not cond():
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        time.sleep(0.01)


def _serving(builder: HlsPublisherBuilder) -> HlsPublisher:
    pub = builder.build()
    pub.push_ts(TS_PACKET)
    pub.cut_segment()
    return pub


def _evict_one_idle_client(pub: HlsPublisher) -> None:
    """Hold the one place of a one-connection server with a silent client,
    then fetch the playlist from a second one."""
    port = pub.local_port()
    assert port is not None
    idle = socket.create_connection(("127.0.0.1", port))
    try:
        _wait_until(lambda: pub.server_stats().connections_accepted == 1, "the first accept")
        with urllib.request.urlopen(  # noqa: S310
            f"http://127.0.0.1:{port}/playlist.m3u8", timeout=10
        ) as resp:
            assert resp.status == 200
        _wait_until(lambda: pub.server_stats().connections_evicted == 1, "the eviction")
    finally:
        idle.close()


def test_server_stats_count_a_request_and_an_eviction_with_the_cap_from_a_url(
    tmp_path: Path,
) -> None:
    url = f"hls://127.0.0.1:0?max_connections=1&output_dir={tmp_path}"
    pub = _serving(HlsPublisher.builder().from_url(url))
    try:
        idle = pub.server_stats()
        assert isinstance(idle, HlsServerStats)
        assert [
            idle.connections_accepted,
            idle.connections_refused_cap,
            idle.connections_evicted,
            idle.request_timeouts,
            idle.heads_too_large,
            idle.write_timeouts,
            idle.accept_errors,
            idle.tls_handshake_failures,
            idle.auth_rejected,
        ] == [0] * 9
        _evict_one_idle_client(pub)
        s = pub.server_stats()
        assert s.connections_accepted == 2
        assert s.connections_evicted == 1
        assert s.connections_refused_cap == 0
    finally:
        pub.close()


def test_the_limits_setter_sets_the_same_cap_as_the_url_key(tmp_path: Path) -> None:
    pub = _serving(
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .http_limits(max_connections=1)
    )
    try:
        _evict_one_idle_client(pub)
        s = pub.server_stats()
        assert (s.connections_accepted, s.connections_evicted) == (2, 1)
    finally:
        pub.close()


def test_the_limits_setter_replaces_what_the_url_named(tmp_path: Path) -> None:
    """`http_limits` replaces all the limits, so the URL's cap of 1 is gone
    and a second connection is taken without closing the first."""
    url = f"hls://127.0.0.1:0?max_connections=1&output_dir={tmp_path}"
    pub = _serving(HlsPublisher.builder().from_url(url).http_limits(max_connections=8))
    try:
        port = pub.local_port()
        first = socket.create_connection(("127.0.0.1", port))
        second = socket.create_connection(("127.0.0.1", port))
        try:
            _wait_until(lambda: pub.server_stats().connections_accepted == 2, "two accepts")
            assert pub.server_stats().connections_evicted == 0
        finally:
            first.close()
            second.close()
    finally:
        pub.close()


def test_a_head_over_the_limit_is_counted(tmp_path: Path) -> None:
    pub = _serving(
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .http_limits(max_header_bytes=256)
    )
    try:
        port = pub.local_port()
        with socket.create_connection(("127.0.0.1", port), timeout=10) as c:
            c.sendall(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\nX-Pad: " + b"a" * 1024 + b"\r\n\r\n")
            assert c.recv(64).startswith(b"HTTP/1.1 431")
        _wait_until(lambda: pub.server_stats().heads_too_large == 1, "the 431 to count")
    finally:
        pub.close()


def test_a_request_without_the_credentials_is_counted(tmp_path: Path) -> None:
    pub = _serving(
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .basic_auth("alice", "s3cret")
    )
    try:
        port = pub.local_port()
        with pytest.raises(urllib.error.HTTPError) as ei:
            urllib.request.urlopen(f"http://127.0.0.1:{port}/playlist.m3u8", timeout=10)  # noqa: S310
        assert ei.value.code == 401
        assert pub.server_stats().auth_rejected == 1
    finally:
        pub.close()


def test_the_handle_of_finish_serving_reads_the_same_counters(tmp_path: Path) -> None:
    pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).mode(HlsMode.VOD).build()
    pub.push_ts(TS_PACKET)
    pub.cut_segment()
    handle = pub.finish_serving()
    with handle:
        port = handle.local_port()
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/playlist.m3u8", timeout=10):  # noqa: S310
            pass
        assert handle.server_stats().connections_accepted >= 1
    with pytest.raises(HlsError) as ei:
        handle.server_stats()
    assert ei.value.kind == HlsErrorKind.FINISHED


def test_server_stats_is_none_without_a_server_and_raises_after_finish(tmp_path: Path) -> None:
    files_only = HlsPublisher.builder().no_server().output_dir(str(tmp_path)).build()
    try:
        assert files_only.server_stats() is None
    finally:
        files_only.finish()

    pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).build()
    pub.finish()
    with pytest.raises(HlsError) as ei:
        pub.server_stats()
    assert ei.value.kind == HlsErrorKind.FINISHED


@pytest.mark.parametrize(
    "limits",
    [
        {"max_connections": 0},
        {"request_timeout_ms": 0},
        {"write_timeout_ms": 0},
        {"max_header_bytes": 0},
        {"max_headers": 0},
        {"max_header_bytes": 64 * 1024 + 1},
        {"max_headers": 1025},
    ],
)
def test_a_limit_the_server_cannot_run_with_is_refused_at_build(
    tmp_path: Path, limits: dict
) -> None:
    b = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).http_limits(**limits)
    with pytest.raises(HlsError) as ei:
        b.build()
    assert ei.value.kind == HlsErrorKind.INVALID_CONFIG
