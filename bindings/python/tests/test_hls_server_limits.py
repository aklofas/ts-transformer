"""The HLS server's limits, its statistics and CORS through `tstrans.hls`.

A client that connects and sends nothing is an idle connection: at the cap
a newcomer takes its place, which the server counts. The tests drive that
over a real socket and read the counters back from the publisher, from a
`MuxPublisher` that holds it, and from the handle `finish_serving()`
returns. The counters are the server's own, so a read never waits for a
push: two tests hold the publisher as a push does and read meanwhile.
"""

from __future__ import annotations

import base64
import socket
import threading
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

from _builders.hang_deadline import call_with_hang_deadline
from _builders.native_hooks import native_hook, shells_hook
from tstrans.exceptions import HlsError, HlsErrorKind
from tstrans.hls import (
    HlsMode,
    HlsPublisher,
    HlsPublisherBuilder,
    HlsServerStats,
    HttpLimits,
    MuxPublisher,
)
from tstrans.mpegts import MuxerProgramConfigBuilder, Pts90khz, VideoCodec

TS_PACKET = b"\x47" + b"\x00" * 187
NAL = b"\x00\x00\x00\x01\x65" + b"\xbb" * 4096

# How long a hold lasts, and the most a read beside it may take.
HOLD_MS = 5000
READ_BOUND_S = 2.0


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


def test_the_limits_setter_changes_the_cap_a_url_named(tmp_path: Path) -> None:
    """`http_limits(max_connections=8)` changes the URL's cap of 1, so a
    second connection is taken without closing the first."""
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


def _get_playlist(port: int, *, auth: str | None = None) -> int:
    req = urllib.request.Request(f"http://127.0.0.1:{port}/playlist.m3u8")
    if auth is not None:
        req.add_header("Authorization", "Basic " + base64.b64encode(auth.encode()).decode())
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:  # noqa: S310
            return resp.status
    except urllib.error.HTTPError as e:
        return e.code


def test_the_handle_of_finish_serving_reads_the_same_counters(tmp_path: Path) -> None:
    pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).mode(HlsMode.EVENT).build()
    pub.push_ts(TS_PACKET)
    pub.cut_segment()
    port = pub.local_port()
    assert _get_playlist(port) == 200
    assert pub.server_stats().connections_accepted == 1
    handle = pub.finish_serving()
    with handle:
        assert handle.server_stats().connections_accepted == 1
        assert _get_playlist(port) == 200
        assert handle.server_stats().connections_accepted == 2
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


def _mux_publisher(tmp_path: Path, url: str | None = None) -> tuple[MuxPublisher, int]:
    """A mux publisher over a serving publisher, and the server's port (read
    before the shell takes the publisher)."""
    b = HlsPublisher.builder()
    b = b.from_url(url) if url else b.bind("127.0.0.1:0")
    pub = b.output_dir(str(tmp_path)).mode(HlsMode.EVENT).build()
    port = pub.local_port()
    assert port is not None
    program = MuxerProgramConfigBuilder(1, 0x100).add_video(0x101, VideoCodec.H264).build()
    return MuxPublisher.with_config_hls(pub, program), port


def test_with_config_hls_builds_its_shell_with_the_gil_released(tmp_path: Path) -> None:
    """The shell's construction reads the publisher under the lock an HTTP
    request holds while it renders a playlist, so it must not wait with the
    GIL: while the construction is held up, another Python thread runs."""
    slow = native_hook("_hls_slow_mux_construction_for_test")
    pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).build()
    program = MuxerProgramConfigBuilder(1, 0x100).add_video(0x101, VideoCodec.H264).build()
    ticks = [0]
    counting = threading.Event()

    def count() -> None:
        while counting.is_set():
            ticks[0] += 1
            time.sleep(0.002)

    counting.set()
    counter = threading.Thread(target=count, daemon=True)
    counter.start()
    _wait_until(lambda: ticks[0] > 0, "the counting thread")
    slow(500)
    before = ticks[0]
    try:
        mp = MuxPublisher.with_config_hls(pub, program)
    finally:
        during = ticks[0] - before
        counting.clear()
        counter.join(10)
    try:
        assert during >= 10, f"the other thread ran {during} times during a 500 ms construction"
    finally:
        mp.finish_into_publisher().close()


def _hold_and_read(holder: object, read) -> object:
    """Hold `holder`'s slot on another thread as a push holds it, read
    meanwhile, and return what the read gave. Fails if the read waited for
    the hold or the hold had ended before the read answered."""
    hold = native_hook("_hls_hold_slot_for_test")
    held = shells_hook("_slot_held_for_test")
    t = threading.Thread(target=hold, args=(holder, HOLD_MS), daemon=True)
    t.start()
    _wait_until(lambda: held(holder), "the hold")
    blocked, got = call_with_hang_deadline(read, READ_BOUND_S)
    still_held = held(holder)
    t.join(HOLD_MS / 1000 + 10)
    assert not blocked, "the read waited behind the held push"
    assert still_held, "the hold had ended when the read answered"
    assert "exc" not in got, got
    return got["value"]


def test_server_stats_answers_while_a_push_holds_the_publisher(tmp_path: Path) -> None:
    pub = _serving(HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)))
    try:
        assert _get_playlist(pub.local_port()) == 200
        s = _hold_and_read(pub, pub.server_stats)
        assert isinstance(s, HlsServerStats)
        assert s.connections_accepted == 1
    finally:
        pub.close()


def test_a_mux_publisher_reads_the_server_stats_while_a_push_holds_it(tmp_path: Path) -> None:
    mp, port = _mux_publisher(tmp_path)
    try:
        mp.push_video(NAL, pts=Pts90khz.from_raw(0), key_frame=True)
        mp.cut_segment()
        assert _get_playlist(port) == 200
        s = _hold_and_read(mp, mp.server_stats)
        assert isinstance(s, HlsServerStats)
        assert s.connections_accepted == 1
    finally:
        mp.finish_into_publisher().close()


def test_a_mux_publisher_counts_requests_while_the_stream_is_live(tmp_path: Path) -> None:
    url = f"hls://127.0.0.1:0?max_connections=1&output_dir={tmp_path}"
    mp, port = _mux_publisher(tmp_path, url)
    for i in range(3):
        mp.push_video(NAL, pts=Pts90khz.from_raw(i * 3000), key_frame=i == 0)
    mp.cut_segment()
    assert mp.server_stats().connections_accepted == 0
    idle = socket.create_connection(("127.0.0.1", port))
    try:
        _wait_until(lambda: mp.server_stats().connections_accepted == 1, "the first accept")
        assert _get_playlist(port) == 200
        _wait_until(lambda: mp.server_stats().connections_evicted == 1, "the eviction")
    finally:
        idle.close()
    hls = mp.finish_into_publisher()
    try:
        with pytest.raises(HlsError) as ei:
            mp.server_stats()
        assert ei.value.kind == HlsErrorKind.CLOSED
        after = hls.server_stats()
        assert (after.connections_accepted, after.connections_evicted) == (2, 1)
    finally:
        hls.close()


def test_a_mux_publisher_without_a_server_reads_none(tmp_path: Path) -> None:
    pub = HlsPublisher.builder().no_server().output_dir(str(tmp_path)).build()
    program = MuxerProgramConfigBuilder(1, 0x100).add_video(0x101, VideoCodec.H264).build()
    mp = MuxPublisher.with_config_hls(pub, program)
    try:
        assert mp.server_stats() is None
    finally:
        mp.finish_into_publisher().close()


def _seconds_until_closed(port: int) -> float:
    """Connect, send nothing, and time how long the server takes to close."""
    start = time.monotonic()
    with socket.create_connection(("127.0.0.1", port), timeout=30) as c:
        c.settimeout(30)
        try:
            while c.recv(64):
                pass
        except (ConnectionResetError, socket.timeout):
            pass
    return time.monotonic() - start


def test_one_limit_changed_keeps_the_others_the_url_named(tmp_path: Path) -> None:
    url = f"hls://127.0.0.1:0?request_timeout=1500&max_connections=4&output_dir={tmp_path}"
    b = HlsPublisher.builder().from_url(url).http_limits(max_connections=8)
    limits = b.http_limits_in_effect()
    assert (limits.max_connections, limits.request_timeout_ms) == (8, 1500)
    pub = _serving(b)
    try:
        took = _seconds_until_closed(pub.local_port())
        assert 1.4 <= took < 6.0, f"the idle connection was closed after {took:.2f} s"
    finally:
        pub.close()


def test_the_later_of_a_url_and_the_limits_call_wins() -> None:
    url = "hls://127.0.0.1:0?request_timeout=1500"
    before = HlsPublisher.builder().http_limits(max_connections=9, request_timeout_ms=8000)
    got = before.from_url(url).http_limits_in_effect()
    assert (got.max_connections, got.request_timeout_ms) == (256, 1500)
    after = HlsPublisher.builder().from_url(url).http_limits(max_connections=9)
    got = after.http_limits_in_effect()
    assert (got.max_connections, got.request_timeout_ms) == (9, 1500)


def test_the_limits_in_effect_read_the_defaults_and_what_was_set() -> None:
    d = HlsPublisher.builder().http_limits_in_effect()
    assert isinstance(d, HttpLimits)
    assert (
        d.max_connections,
        d.request_timeout_ms,
        d.write_timeout_ms,
        d.min_send_rate,
        d.send_buffer,
        d.max_header_bytes,
        d.max_headers,
    ) == (256, 10_000, 30_000, 32 * 1024, 256 * 1024, 16 * 1024, 64)
    b = HlsPublisher.builder().from_url("hls://127.0.0.1:0?write_timeout=700&max_headers=9")
    assert b.http_limits_in_effect().write_timeout_ms == 700
    b.http_limits(send_buffer=0)
    got = b.http_limits_in_effect()
    assert (got.write_timeout_ms, got.max_headers, got.send_buffer) == (700, 9, 0)
    assert got.max_connections == d.max_connections
    assert got == b.http_limits_in_effect()
    assert got != d
    assert repr(got).startswith("HttpLimits(max_connections=256, request_timeout_ms=10000, ")


@pytest.mark.parametrize(
    "user,password",
    [("", "hunter2"), ("viewer", ""), ("vie:wer", "hunter2")],
)
def test_basic_auth_refuses_an_empty_or_colon_credential_at_build(
    tmp_path: Path, user: str, password: str
) -> None:
    b = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).basic_auth(user, password)
    with pytest.raises(HlsError) as ei:
        b.build()
    assert ei.value.kind == HlsErrorKind.INVALID_CONFIG
    for value in ("hunter2", "vie:wer"):
        assert value not in str(ei.value) and value not in repr(ei.value)


def test_basic_auth_takes_a_colon_in_the_password(tmp_path: Path) -> None:
    pub = _serving(
        HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).basic_auth("viewer", "a:b")
    )
    try:
        port = pub.local_port()
        assert _get_playlist(port) == 401
        assert _get_playlist(port, auth="viewer:a:b") == 200
        assert _get_playlist(port, auth="viewer:a") == 401
    finally:
        pub.close()


def test_cors_origin_answers_a_preflight_before_auth_and_marks_every_response(tmp_path: Path) -> None:
    pub = _serving(
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .basic_auth("viewer", "hunter2")
        .cors_origin("https://ui.example")
    )
    try:
        url = f"http://127.0.0.1:{pub.local_port()}/playlist.m3u8"
        preflight = urllib.request.Request(
            url,
            method="OPTIONS",
            headers={"Origin": "https://ui.example", "Access-Control-Request-Method": "GET"},
        )
        with urllib.request.urlopen(preflight, timeout=10) as resp:  # noqa: S310
            assert resp.status == 204
            assert resp.headers["Access-Control-Allow-Origin"] == "https://ui.example"
        with pytest.raises(urllib.error.HTTPError) as ei:
            urllib.request.urlopen(url, timeout=10)  # noqa: S310
        with ei.value as refused:
            assert refused.code == 401
            assert refused.headers["Access-Control-Allow-Origin"] == "https://ui.example"
    finally:
        pub.close()


def test_cors_origin_refuses_text_that_is_no_origin_at_build(tmp_path: Path) -> None:
    def builder(origin: str) -> HlsPublisherBuilder:
        return HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).cors_origin(origin)

    for origin in (
        "",
        "ui.example",
        "https://ui.example/",
        "https://UI.example",
        "https://ui.example:443",
        "http://ui.example:80",
        "https://ui.example\r\nX-Injected: 1",
    ):
        with pytest.raises(HlsError) as ei:
            builder(origin).build()
        assert ei.value.kind == HlsErrorKind.INVALID_CONFIG, origin
        builder(origin).no_server().build().close()
