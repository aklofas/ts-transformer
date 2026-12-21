"""An ordinary close of a `tcp://` sender waits for its receiver, at most
twice the round trip (250 ms on loopback), with the GIL released; `finish()`
raises when the close could not deliver what the sends accepted.
"""

from __future__ import annotations

import socket
import struct
import sys
import threading
import time

import pytest

from tstrans import shells
from tstrans.exceptions import TcpError, TcpErrorKind

BUNDLE = 1316
WAIT_S = 20.0
IS_LINUX = sys.platform.startswith("linux")


def _numbered(bundles: int) -> bytes:
    """`bundles` bundles of TS packets, each packet carrying its number."""
    out = bytearray()
    for k in range(bundles * BUNDLE // 188):
        out += bytes([0x47, 0x1F, 0xFF, 0x10]) + k.to_bytes(4, "big") + bytes(180)
    return bytes(out)


def _listener(small_window: bool) -> socket.socket:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    if small_window:
        # Before listen(), so the accepted connection advertises 4 KiB.
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    srv.settimeout(WAIT_S)
    return srv


def _send_all(tx: shells.Sender, payload: bytes) -> None:
    for off in range(0, len(payload), BUNDLE):
        tx.send_bytes(payload[off : off + BUNDLE])
    tx.flush()


@pytest.mark.skipif(not IS_LINUX, reason="needs Linux's count of unsent bytes")
def test_finish_raises_when_the_receiver_resets_during_the_close() -> None:
    """The receiver reads nothing and resets the connection 50 ms into the
    close: what the sender's kernel held is lost, and `finish()` says so."""
    srv = _listener(small_window=True)
    closing = threading.Event()

    def peer() -> None:
        conn, _ = srv.accept()
        closing.wait(WAIT_S)
        time.sleep(0.05)
        conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        conn.close()

    t = threading.Thread(target=peer, daemon=True)
    t.start()
    try:
        port = srv.getsockname()[1]
        # 48 bundles fit the send buffer asked for, so no send waits.
        tx = shells.Sender.open(f"tcp://127.0.0.1:{port}?sndbuf=256K")
        _send_all(tx, _numbered(48))
        closing.set()
        t0 = time.monotonic()
        with pytest.raises(TcpError) as ei:
            tx.finish()
        took = time.monotonic() - t0
        print(f"finish took {took * 1000:.1f} ms and raised {ei.value!r}")
        assert ei.value.kind == TcpErrorKind.BROKEN, ei.value
        assert "undelivered" in str(ei.value), ei.value
        t.join(WAIT_S)
    finally:
        srv.close()


def test_a_close_to_a_receiver_that_stays_open_lets_other_threads_run() -> None:
    """The receiver reads everything and keeps its socket open: `close()`
    waits for its bound, and another Python thread runs meanwhile."""
    srv = _listener(small_window=False)
    stop = threading.Event()

    def peer() -> None:
        conn, _ = srv.accept()
        conn.settimeout(0.02)
        with conn:
            while not stop.is_set():
                try:
                    conn.recv(64 * 1024)
                except TimeoutError:
                    pass

    threading.Thread(target=peer, daemon=True).start()
    ticks = [0]
    counting = threading.Event()

    def count() -> None:
        while counting.is_set():
            ticks[0] += 1
            time.sleep(0.002)

    try:
        port = srv.getsockname()[1]
        tx = shells.Sender.open(f"tcp://127.0.0.1:{port}")
        _send_all(tx, _numbered(10))
        counting.set()
        counter = threading.Thread(target=count, daemon=True)
        counter.start()
        time.sleep(0.02)
        before = ticks[0]
        t0 = time.monotonic()
        tx.close()
        took = time.monotonic() - t0
        during = ticks[0] - before
        counting.clear()
        counter.join(WAIT_S)
        print(f"the close took {took * 1000:.1f} ms; the other thread ran {during} times meanwhile")
        assert took >= 0.2, f"the close took {took * 1000:.1f} ms; its bound on loopback is 250 ms"
        assert during >= 10, f"the other thread ran {during} times during a {took * 1000:.1f} ms close"
    finally:
        stop.set()
        srv.close()
