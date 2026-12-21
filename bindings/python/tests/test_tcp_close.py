"""An ordinary close of a `tcp://` sender waits for its receiver, at most
twice the round trip (250 ms on loopback), with the GIL released; `finish()`
raises when the close could not deliver what the sends accepted. A sender
left open at interpreter exit closes in order without that wait, over
`tcps://` with its `close_notify`.
"""

from __future__ import annotations

import os
import socket
import struct
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path

import pytest

import tstrans
from tstrans import shells, tcp
from tstrans.exceptions import TcpError, TcpErrorKind

from _builders.numbered import numbered

BUNDLE = 1316
WAIT_S = 20.0
IS_LINUX = sys.platform.startswith("linux")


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
        _send_all(tx, numbered(48))
        closing.set()
        t0 = time.monotonic()
        with pytest.raises(TcpError) as ei:
            tx.finish()
        took = time.monotonic() - t0
        print(f"finish took {took * 1000:.1f} ms and raised {ei.value!r}")
        assert ei.value.kind == TcpErrorKind.BROKEN, ei.value
        assert "bytes the sender had not yet sent were lost" in str(ei.value), ei.value
        t.join(WAIT_S)
    finally:
        srv.close()


def _read_until(conn: socket.socket, stop: threading.Event) -> None:
    """Read everything `conn` receives, keeping it open until `stop`."""
    conn.settimeout(0.02)
    with conn:
        while not stop.is_set():
            try:
                conn.recv(64 * 1024)
            except TimeoutError:
                pass


def _assert_the_close_waits_and_other_threads_run(close: object) -> None:
    """`close()` to a receiver that read everything and stays open waits for
    its bound, and another Python thread runs meanwhile."""
    ticks = [0]
    counting = threading.Event()

    def count() -> None:
        while counting.is_set():
            ticks[0] += 1
            time.sleep(0.002)

    counting.set()
    counter = threading.Thread(target=count, daemon=True)
    counter.start()
    time.sleep(0.02)
    before = ticks[0]
    t0 = time.monotonic()
    close()  # type: ignore[operator]
    took = time.monotonic() - t0
    during = ticks[0] - before
    counting.clear()
    counter.join(WAIT_S)
    print(f"the close took {took * 1000:.1f} ms; the other thread ran {during} times meanwhile")
    assert took >= 0.2, f"the close took {took * 1000:.1f} ms; its bound on loopback is 250 ms"
    assert during >= 10, f"the other thread ran {during} times during a {took * 1000:.1f} ms close"


def test_a_close_to_a_receiver_that_stays_open_lets_other_threads_run() -> None:
    """The receiver reads everything and keeps its socket open: `close()`
    waits for its bound, and another Python thread runs meanwhile."""
    srv = _listener(small_window=False)
    stop = threading.Event()
    threading.Thread(target=lambda: _read_until(srv.accept()[0], stop), daemon=True).start()
    try:
        port = srv.getsockname()[1]
        tx = shells.Sender.open(f"tcp://127.0.0.1:{port}")
        _send_all(tx, numbered(10))
        _assert_the_close_waits_and_other_threads_run(tx.close)
    finally:
        stop.set()
        srv.close()


def test_a_close_of_a_transport_that_sent_directly_waits_for_its_receiver() -> None:
    """An accepted `tcp.Transport` sends directly, then `close()`, to a
    dialer that reads everything and keeps its socket open: the close waits
    for its bound, as a shell's does, and another Python thread runs
    meanwhile."""
    listener = tcp.Listener.builder().bind("127.0.0.1:0").build()
    stop = threading.Event()
    port = listener.local_port()
    threading.Thread(
        target=lambda: _read_until(socket.create_connection(("127.0.0.1", port), WAIT_S), stop),
        daemon=True,
    ).start()
    try:
        tx = listener.accept_blocking()
        payload = numbered(10)
        for off in range(0, len(payload), BUNDLE):
            tx.send(payload[off : off + BUNDLE])
        _assert_the_close_waits_and_other_threads_run(tx.close)
    finally:
        stop.set()
        listener.close()


_EXIT_WITH_SENDERS_OPEN = """
    import sys, time
    from tstrans import shells

    port, n = int(sys.argv[1]), int(sys.argv[2])
    payload = bytearray()
    for k in range(10 * 1316 // 188):
        payload += bytes([0x47, 0x1F, 0xFF, 0x10]) + k.to_bytes(4, "big") + bytes(180)
    senders = []
    for _ in range(n):
        tx = shells.Sender.open(f"tcp://127.0.0.1:{port}")
        for off in range(0, len(payload), 1316):
            tx.send_bytes(bytes(payload[off : off + 1316]))
        tx.flush()
        senders.append(tx)
    print(f"EXIT_AT {time.time():.6f}", flush=True)
"""


def test_an_exit_with_senders_left_open_does_not_wait_for_their_receivers() -> None:
    """Four senders left open at exit, each to a receiver that reads
    everything and stays open: the exit waits no close bound per sender,
    and each receiver still gets every byte, then the end of the stream."""
    n = 4
    srv = _listener(small_window=False)
    srv.listen(n)
    ends: list[tuple[bytes, OSError | None]] = []
    lock = threading.Lock()

    def read_one(conn: socket.socket) -> None:
        conn.settimeout(WAIT_S)
        got = bytearray()
        end = None
        try:
            while chunk := conn.recv(64 * 1024):
                got += chunk
        except OSError as e:
            end = e
        with lock:
            ends.append((bytes(got), end))
        # Open past the close's bound, so only a wait for it would show.
        time.sleep(3.0)
        conn.close()

    def accept_all() -> None:
        for _ in range(n):
            conn, _ = srv.accept()
            threading.Thread(target=read_one, args=(conn,), daemon=True).start()

    threading.Thread(target=accept_all, daemon=True).start()
    try:
        port = srv.getsockname()[1]
        pkg_parent = str(Path(tstrans.__file__).resolve().parent.parent)
        child = subprocess.Popen(
            [sys.executable, "-c", textwrap.dedent(_EXIT_WITH_SENDERS_OPEN), str(port), str(n)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env={**os.environ, "PYTHONPATH": pkg_parent},
        )
        assert child.stdout is not None
        line = child.stdout.readline()
        assert line.startswith("EXIT_AT "), line + child.communicate(timeout=WAIT_S)[1]
        exit_at = float(line.split()[1])
        _, err = child.communicate(timeout=WAIT_S)
        took = time.time() - exit_at
        print(f"the exit with {n} senders left open took {took * 1000:.0f} ms")
        assert child.returncode == 0, err
        assert took < 0.5, f"the exit with {n} senders left open took {took * 1000:.0f} ms"
        deadline = time.monotonic() + WAIT_S
        while len(ends) < n and time.monotonic() < deadline:
            time.sleep(0.01)
        want = numbered(10)
        assert len(ends) == n, f"{len(ends)} of {n} receivers saw their stream end"
        for got, end in ends:
            assert end is None, f"a receiver read {len(got)} bytes, then {end!r}"
            assert got == want, f"a receiver read {len(got)} of {len(want)} bytes"
    finally:
        srv.close()


_EXIT_WITH_A_TLS_SENDER_OPEN = """
    import sys
    from tstrans import shells

    port, ca = int(sys.argv[1]), sys.argv[2]
    payload = bytearray()
    for k in range(10 * 1316 // 188):
        payload += bytes([0x47, 0x1F, 0xFF, 0x10]) + k.to_bytes(4, "big") + bytes(180)
    tx = shells.Sender.open(f"tcps://127.0.0.1:{port}?ca={ca}")
    for off in range(0, len(payload), 1316):
        tx.send_bytes(bytes(payload[off : off + 1316]))
    tx.flush()
    print("OPEN", flush=True)
"""


def test_a_tls_sender_left_open_at_exit_ends_its_stream_with_close_notify() -> None:
    """A `tcps://` sender left open at exit, to a receiver that reads
    everything: the exit writes what the send buffer takes at once, so the
    receiver gets every byte, then the `close_notify`, not a truncated
    stream."""
    tls = Path(__file__).parent / "fixtures" / "tls"
    cert, key = str(tls / "cert.pem"), str(tls / "key.pem")
    listener = tcp.Listener.builder().bind("127.0.0.1:0").tls(cert, key).build()
    ends: list[tuple[bytes, TcpError | None]] = []

    def read_all() -> None:
        peer = listener.accept_blocking()
        got = bytearray()
        buf = bytearray(64 * 1024)
        end = None
        try:
            while n := peer.recv(buf):
                got += buf[:n]
        except TcpError as e:
            end = e
        ends.append((bytes(got), end))
        peer.close()

    reader = threading.Thread(target=read_all, daemon=True)
    reader.start()
    try:
        pkg_parent = str(Path(tstrans.__file__).resolve().parent.parent)
        child = subprocess.run(
            [
                sys.executable,
                "-c",
                textwrap.dedent(_EXIT_WITH_A_TLS_SENDER_OPEN),
                str(listener.local_port()),
                cert,
            ],
            capture_output=True,
            text=True,
            timeout=WAIT_S,
            env={**os.environ, "PYTHONPATH": pkg_parent},
        )
        assert child.returncode == 0 and child.stdout == "OPEN\n", child.stdout + child.stderr
        reader.join(WAIT_S)
        assert ends, "the receiver's reads did not end"
        got, end = ends[0]
        print(f"the receiver read {len(got)} bytes, then {end!r}")
        assert got == numbered(10), f"the receiver read {len(got)} of {len(numbered(10))} bytes"
        assert end is not None and "peer closed connection" in str(end), (
            f"the stream did not end with close_notify: {end!r}"
        )
    finally:
        listener.close()
