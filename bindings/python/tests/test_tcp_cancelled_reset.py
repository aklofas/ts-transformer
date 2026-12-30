"""A `tcp://` sender whose caller cancelled it resets its connection at the
end when bytes it wrote are still in the machine; every other end delivers
every byte in order.

The peer is a plain socket whose receive buffer is set before `listen()`, so
it stays at 4 096 bytes and the sender's bytes wait in the sender's kernel
while the peer does not read. A guard first checks, on Linux, that bytes were
still held there when the end returned ("precondition not met" otherwise):
only then does an ordered close have anything to lose.
"""

from __future__ import annotations

import gc
import os
import socket
import struct
import subprocess
import sys
import textwrap
import threading
import time
from collections.abc import Callable
from pathlib import Path

import pytest

import tstrans
from tstrans import shells, tcp
from tstrans.exceptions import TcpError, TcpErrorKind, TstError

from _builders.native_hooks import tcp_hook
from _builders.numbered import numbered
from _builders.wait import wait_for

BUNDLE = 1316
WAIT_S = 20.0
IS_LINUX = sys.platform.startswith("linux")

# Linux only: there the kernel holds the whole payload while the peer waits,
# and a test can count it. What the binding adds, whose cancel is the
# caller's, does not depend on the platform; the reset itself is tested on
# macOS and Windows in the tst-tcp crate.
pytestmark = pytest.mark.skipif(not IS_LINUX, reason="needs Linux's count of unsent bytes")
PKG_PARENT = str(Path(tstrans.__file__).resolve().parent.parent)


def _queued(conn: socket.socket) -> int | None:
    """The bytes waiting in `conn`'s receive queue (FIONREAD), where the
    platform has the call."""
    try:
        import fcntl
        import termios
    except ImportError:
        return None
    buf = fcntl.ioctl(conn.fileno(), termios.FIONREAD, struct.pack("i", 0))
    return int(struct.unpack("i", buf)[0])


def _unacknowledged(conn: socket.socket) -> int:
    """The bytes `conn` wrote that its peer's kernel has not acknowledged
    (Linux's SIOCOUTQ)."""
    import fcntl
    import termios

    buf = fcntl.ioctl(conn.fileno(), termios.TIOCOUTQ, struct.pack("i", 0))
    return int(struct.unpack("i", buf)[0])


class _Peer:
    """One accepted connection that reads only when told: then at once, or
    8 KiB every 10 ms. It records what it read and how its reads ended."""

    def __init__(self, slow: bool) -> None:
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen(1)
        self._srv.settimeout(WAIT_S)
        self.port = self._srv.getsockname()[1]
        self._conn: socket.socket | None = None
        self._accepted = threading.Event()
        self._go = threading.Event()
        self._done = threading.Event()
        self.data = bytearray()
        self.end: OSError | None = None
        threading.Thread(target=self._run, args=(slow,), daemon=True).start()

    def _run(self, slow: bool) -> None:
        try:
            conn, _ = self._srv.accept()
        except OSError as e:
            self.end = e
            self._done.set()
            return
        self._conn = conn
        self._accepted.set()
        self._go.wait(2 * WAIT_S)
        with conn:
            try:
                while chunk := conn.recv(8 * 1024):
                    self.data += chunk
                    if slow:
                        time.sleep(0.01)
            except OSError as e:
                self.end = e
        self._done.set()

    def url(self, query: str = "") -> str:
        return f"tcp://127.0.0.1:{self.port}{query}"

    def go(self) -> None:
        self._go.set()

    def send_unread(self, data: bytes) -> None:
        """Write `data` to the sender, which never reads it, and wait until
        the sender's kernel holds it."""
        assert self._accepted.wait(WAIT_S), "the sender never connected"
        conn = self._conn
        assert conn is not None
        conn.sendall(data)
        wait_for("the sender's kernel taking the peer's bytes", lambda: _unacknowledged(conn) == 0, WAIT_S)

    def to_end(self) -> OSError | None:
        """How the reads ended: `None` for the end of file."""
        self.go()
        assert self._done.wait(WAIT_S), f"the peer's reads did not end within {WAIT_S} s"
        return self.end

    def assert_kernel_held(self, sent: int, what: str) -> None:
        """On Linux, fail unless bytes were still in the sender's kernel:
        what the peer has queued plus what it has read is fewer than
        `sent`. Elsewhere, print it."""
        assert self._accepted.wait(WAIT_S), "the sender never connected"
        assert self._conn is not None
        queued = _queued(self._conn)
        line = f"precondition {what}: sent {sent}, peer queued {queued}, peer read {len(self.data)}"
        print(line)
        if IS_LINUX:
            assert queued is not None and queued + len(self.data) < sent, f"precondition not met: {line}"

    def close(self) -> None:
        self._go.set()
        self._srv.close()


def _send_until_parked(send: Callable[[bytes], None], cancel: Callable[[], None]) -> int:
    """Send bundles until a send has not returned for 300 ms, then fire
    `cancel` from another thread; the parked send then raises. Returns the
    bytes the sends took."""
    bundle = numbered(1)
    last = [time.monotonic()]
    stop = threading.Event()

    def watchdog() -> None:
        deadline = time.monotonic() + WAIT_S
        while time.monotonic() - last[0] < 0.3 and time.monotonic() < deadline and not stop.is_set():
            time.sleep(0.01)
        cancel()

    w = threading.Thread(target=watchdog, daemon=True)
    w.start()
    sent = 0
    try:
        while True:
            send(bundle)
            sent += len(bundle)
            last[0] = time.monotonic()
    except TstError as e:
        print(f"the send ended after {sent} bytes: {e!r}")
    finally:
        stop.set()
        w.join(WAIT_S)
    return sent


def _send_all(send: Callable[[bytes], None], payload: bytes) -> None:
    for off in range(0, len(payload), BUNDLE):
        send(payload[off : off + BUNDLE])


def _assert_reset(peer: _Peer, sent: int) -> None:
    end = peer.to_end()
    print(f"the peer read {len(peer.data)} of {sent} bytes, then {end!r}")
    assert isinstance(end, ConnectionResetError), f"the peer's reads ended with {end!r}, not a reset"
    assert len(peer.data) < sent


def _assert_every_byte(peer: _Peer, payload: bytes) -> None:
    end = peer.to_end()
    assert end is None, f"the peer's reads ended with {end!r}"
    assert bytes(peer.data) == payload, f"the peer read {len(peer.data)} of {len(payload)} bytes"


def test_a_parked_sender_cancelled_then_closed_resets() -> None:
    """The caller's cancel of a parked sender, then `close()`: the peer reads a reset."""
    peer = _Peer(slow=False)
    try:
        tx = shells.Sender.open(peer.url("?sndbuf=4096"))
        handle = tx.cancel_handle()
        sent = _send_until_parked(tx.send_bytes, handle.cancel)
        tx.close()
        _assert_reset(peer, sent)
    finally:
        peer.close()


def test_a_sender_left_by_its_with_block_delivers_every_byte() -> None:
    """The `with` exit is the ordinary close, although it cancels first."""
    peer = _Peer(slow=True)
    payload = numbered(399)
    try:
        with shells.Sender.open(peer.url()) as tx:
            _send_all(tx.send_bytes, payload)
            tx.flush()
        peer.assert_kernel_held(len(payload), "with exit")
        _assert_every_byte(peer, payload)
    finally:
        peer.close()


def test_a_parked_tcp_transport_cancelled_then_closed_resets() -> None:
    """The same through a `tcp.Transport`: its cancel handle is the caller's."""
    peer = _Peer(slow=False)
    try:
        t = tcp.Transport.builder().url(peer.url("?sndbuf=4096")).build()
        sent = _send_until_parked(t.send, t.cancel_handle().cancel)
        t.close()
        _assert_reset(peer, sent)
    finally:
        peer.close()


def test_a_conversion_nothing_overtakes_leaves_the_connection_open() -> None:
    """A conversion that wins hands the connection on as it is: the shell
    sends on it and the peer reads every byte before the end."""
    peer = _Peer(slow=False)
    payload = numbered(8)
    try:
        t = tcp.Transport.builder().url(peer.url()).build()
        tx = t.into_sender()
        _send_all(tx.send_bytes, payload)
        tx.close()
        _assert_every_byte(peer, payload)
    finally:
        peer.close()


def _convert_with_a_call_at_the_pause(
    t: tcp.Transport, in_decision: bool, call: Callable[[], None]
) -> object:
    """Run `t.into_sender()` on a thread, hold it at the conversion's pause,
    run `call` there and let the conversion go on. What the conversion
    returned or raised."""
    pause = tcp_hook("_conversion_pause_for_test")
    parked = tcp_hook("_conversion_parked_for_test")
    release = tcp_hook("_conversion_release_for_test")
    outcome: list[object] = []

    def convert() -> None:
        try:
            outcome.append(t.into_sender())
        except BaseException as e:  # whatever it is, the caller's assertion shows it
            outcome.append(e)

    pause(in_decision)
    converter = threading.Thread(target=convert, daemon=True)
    converter.start()
    try:
        wait_for("the conversion reaching its pause", parked, WAIT_S)
        call()
    finally:
        release()
        converter.join(WAIT_S)
    assert not converter.is_alive(), "the conversion did not return"
    return outcome[0]


def test_a_close_inside_a_conversion_ends_the_connection_in_order() -> None:
    """A `close()` that lands between the two steps of a conversion's
    decision: the connection still gets the ordinary close. The peer wrote
    bytes nobody read, so a connection merely dropped would be reset."""
    peer = _Peer(slow=False)
    payload = numbered(8)
    try:
        t = tcp.Transport.builder().url(peer.url()).build()
        peer.go()
        _send_all(t.send, payload)
        wait_for("the peer reading the payload", lambda: len(peer.data) == len(payload), WAIT_S)
        peer.send_unread(bytes(4096))
        outcome = _convert_with_a_call_at_the_pause(t, True, t.close)
        # The close ran to its end inside the decision, so it took the connection.
        assert isinstance(outcome, TcpError) and outcome.kind == TcpErrorKind.CLOSED, repr(outcome)
        _assert_every_byte(peer, payload)
    finally:
        peer.close()


def test_a_cancel_just_before_a_conversion_decides_resets() -> None:
    """The caller's cancel lands after the conversion's checks and before
    its decision: the conversion is refused and ends the connection as a
    `close()` after that cancel does, with a reset while bytes are unsent."""
    peer = _Peer(slow=False)
    payload = numbered(48)
    try:
        # 48 bundles fit the send buffer asked for, so no send waits.
        t = tcp.Transport.builder().url(peer.url("?sndbuf=256K")).build()
        handle = t.cancel_handle()
        _send_all(t.send, payload)
        peer.assert_kernel_held(len(payload), "before the conversion")
        outcome = _convert_with_a_call_at_the_pause(t, False, handle.cancel)
        assert isinstance(outcome, TcpError) and outcome.kind == TcpErrorKind.CLOSED, repr(outcome)
        # No close() yet: the refused conversion ended the connection.
        _assert_reset(peer, len(payload))
        t.close()
    finally:
        peer.close()


def test_a_finished_sender_cancelled_then_closed_delivers_every_byte() -> None:
    """The first end wins."""
    peer = _Peer(slow=True)
    payload = numbered(399)
    try:
        tx = shells.Sender.open(peer.url())
        _send_all(tx.send_bytes, payload)
        tx.finish()
        tx.cancel_handle().cancel()
        tx.close()
        peer.assert_kernel_held(len(payload), "finish, cancel, close")
        _assert_every_byte(peer, payload)
    finally:
        peer.close()


def test_a_sender_collected_without_close_delivers_every_byte() -> None:
    """The implicit drop's own cancel is not the caller's."""
    peer = _Peer(slow=True)
    payload = numbered(100)
    try:
        tx = shells.Sender.open(peer.url("?sndbuf=256K"))
        _send_all(tx.send_bytes, payload)
        tx.flush()
        del tx
        gc.collect()
        peer.assert_kernel_held(len(payload), "collected")
        _assert_every_byte(peer, payload)
    finally:
        peer.close()


def test_a_parked_sender_cancelled_then_collected_resets() -> None:
    """The collection of a sender the caller cancelled is its end."""
    peer = _Peer(slow=False)
    try:
        tx = shells.Sender.open(peer.url("?sndbuf=4096"))
        handle = tx.cancel_handle()
        sent = _send_until_parked(tx.send_bytes, handle.cancel)
        del tx
        gc.collect()
        _assert_reset(peer, sent)
    finally:
        peer.close()


_EXIT_SCRIPT = """
    import atexit, gc, sys

    tx = None

    def drop_the_sender():
        global tx
        tx = None
        gc.collect()

    if sys.argv[2] == "handler":
        # Registered before the import, so it runs after the library's exit
        # hook has fired every shell's cancel.
        atexit.register(drop_the_sender)

    from tstrans import shells

    tx = shells.Sender.open(sys.argv[1])
    payload = bytearray()
    for k in range(100 * 1316 // 188):
        payload += bytes([0x47, 0x1F, 0xFF, 0x10]) + k.to_bytes(4, "big") + bytes(180)
    for off in range(0, len(payload), 1316):
        tx.send_bytes(bytes(payload[off : off + 1316]))
    tx.flush()
"""


def _run_to_exit(peer: _Peer, how: str) -> subprocess.CompletedProcess[str]:
    r = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(_EXIT_SCRIPT), peer.url("?sndbuf=256K"), how],
        capture_output=True,
        text=True,
        timeout=WAIT_S,
        env={**os.environ, "PYTHONPATH": PKG_PARENT, "TSTRANS_LOG": "info"},
    )
    shell_closed = "Sender closed" in r.stderr
    print(f"exit {how}: code {r.returncode}, the shell's Drop ran: {shell_closed}")
    assert r.returncode == 0, r.stderr
    return r


def test_a_sender_open_at_interpreter_exit_delivers_every_byte() -> None:
    """The exit hook's cancel is not the caller's."""
    peer = _Peer(slow=True)
    payload = numbered(100)
    try:
        r = _run_to_exit(peer, "handler")
        assert "Sender closed" in r.stderr, "the handler did not drop the sender: " + r.stderr
        peer.assert_kernel_held(len(payload), "at exit")
        _assert_every_byte(peer, payload)
    finally:
        peer.close()


def test_a_sender_left_in_a_module_global_at_exit_delivers_every_byte() -> None:
    """Without a handler, CPython drops the module-global shell while
    it finalises, after the exit hook: that end is the ordinary close too."""
    peer = _Peer(slow=True)
    payload = numbered(100)
    try:
        r = _run_to_exit(peer, "none")
        assert "Sender closed" in r.stderr, "the interpreter did not drop the sender: " + r.stderr
        peer.assert_kernel_held(len(payload), "at exit, no handler")
        _assert_every_byte(peer, payload)
    finally:
        peer.close()
