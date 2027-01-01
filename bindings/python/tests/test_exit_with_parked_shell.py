"""Leaving a shell parked in a native call must not
wedge (or abort) interpreter exit.

`tst_srt` registers `srt_cleanup` with C `atexit`, and `srt_cleanup` joins
libsrt's `SRT:GC` thread, which cannot finish while a socket is still
parked in `accept()` / `recv()`. Before the guard, a script that simply
forgot to `close()` a listener hung forever at exit (observed twice as a
pytest that printed its summary and never returned).

`tstrans._native` registers `_fire_cancel_sources_at_exit` with Python's
`atexit` at import; Python's callbacks run before the C-level ones, so
every live shell is cancelled in time for teardown to complete. The hook
SKIPS sources that already latched (every `close()` goes cancel-first), so
a program that closed everything pays neither the cancel walk nor the
settle window — `test_the_exit_hook_reports_nothing_open_after_a_clean_close`
is the observable for that, via the count the hook returns.

These run in a subprocess with a hard deadline — a regression here is a
HANG, which no in-process assertion could catch.
"""

from __future__ import annotations

import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

import tstrans

PKG_PARENT = str(Path(tstrans.__file__).resolve().parent.parent)


def _run(script: str, timeout: float = 30.0, what: str = "") -> subprocess.CompletedProcess[str]:
    """Run `script` in a child interpreter. A `TimeoutExpired` IS the
    regression this module exists to catch, so it becomes a named failure
    rather than an error."""
    import os

    try:
        return subprocess.run(
            [sys.executable, "-c", textwrap.dedent(script)],
            capture_output=True,
            text=True,
            timeout=timeout,
            env={**os.environ, "PYTHONPATH": PKG_PARENT},
        )
    except subprocess.TimeoutExpired:
        pytest.fail(
            f"interpreter did not exit within {timeout}s{what} — "
            "a parked native call was not released before exit"
        )


# The latch shape every parked-shell script below uses: set an Event
# immediately before the native call and a second one in a `finally`, then
# assert (bounded) that the call has NOT returned. The assertion — not a
# clock reading — is what proves the worker is inside the native call with
# the GIL released; without it a `sleep()` that lost its race would make
# the whole test vacuous (it would pass with the guard removed).
_PARK_LATCH = """
    import threading, time

    entered = threading.Event()
    returned = threading.Event()

    def _park(call):
        def run():
            entered.set()
            try:
                call()
            finally:
                returned.set()
        return run

    def assert_parked():
        assert entered.wait(10.0), "worker never reached the native call"
        # Bounded: hand the GIL over a few times and require the call to
        # still be outstanding. 200 ms ceiling, no wall-clock assertion.
        for _ in range(20):
            if returned.is_set():
                break
            time.sleep(0.01)
        assert not returned.is_set(), "the native call returned; nothing is parked"
        print("PARKED", flush=True)
"""

PARKED_LISTENER = (
    _PARK_LATCH
    + """
    import tstrans.srt as srt

    lst = srt.Builder("srt://127.0.0.1:0?mode=listener").listen()
    threading.Thread(target=_park(lambda: lst.accept()), daemon=True).start()
    assert_parked()
    # Deliberately no close(): the leaked-parked-thread shape.
"""
)

# The ONE shape `util::SlotCancel` / `register_accept_slot` exist for: the
# FIRST accept happens INSIDE `Receiver.open`, so no Python handle exists
# yet, and without an `OpenCancel` nothing the user holds could cancel it.
# The binding registers the `CancelSlot` it hands `SrtUrl::accept_one` for
# the duration of the call, so the exit hook can reach it either way.
PARKED_IN_FROM_URL = (
    _PARK_LATCH
    + """
    from tstrans import shells

    threading.Thread(
        target=_park(lambda: shells.Receiver.open("srt://127.0.0.1:0?mode=listener")),
        daemon=True,
    ).start()
    assert_parked()
    # No handle to close: open has not returned.
"""
)

PARKED_UDP_RECEIVER = (
    _PARK_LATCH
    + """
    import tstrans.udp as udp

    rx = udp.RecvTransport.builder().bind_url("udp://127.0.0.1:0").build()
    threading.Thread(target=_park(lambda: rx.recv()), daemon=True).start()
    assert_parked()
"""
)


def test_exit_is_clean_with_a_listener_parked_in_accept() -> None:
    """The guard's reason for existing. Without it this process never
    exits; the subprocess deadline is the failure mode."""
    r = _run(PARKED_LISTENER, what=" with a listener parked in accept()")
    assert "PARKED" in r.stdout, r.stderr
    # 0 = clean. 124 would be the old hang; 134 (SIGABRT) was the woken
    # thread losing its race with finalisation, before the settle window in
    # `fire_cancel_sources_at_exit` and a PyO3 that hangs such a thread.
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


def test_exit_is_clean_with_a_udp_receiver_parked_in_recv() -> None:
    """udp parks in a pure-kernel poll loop with no C `atexit` partner, so
    it does not depend on the exit guard — pinned so a future
    change to the udp recv loop cannot regress it."""
    r = _run(PARKED_UDP_RECEIVER, what=" with a udp receiver parked in recv()")
    assert "PARKED" in r.stdout, r.stderr
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


def test_the_exit_hook_reports_nothing_open_after_a_clean_close() -> None:
    """A clean exit must be FREE: `close()` latches the shell's
    `CancelSource`, so the hook skips it and never reaches the settle
    window. The hook's return value (how many sources it fired) is the
    observable — 0 here, non-zero in the companion test below."""
    r = _run(
        """
        import tstrans.srt as srt
        from tstrans._native import _fire_cancel_sources_at_exit

        lst = srt.Builder("srt://127.0.0.1:0?mode=listener").listen()
        lst.close()
        print("HOOK=%d" % _fire_cancel_sources_at_exit(), flush=True)
        """,
        timeout=20.0,
        what=" after a clean close",
    )
    assert "HOOK=0" in r.stdout, f"{r.stdout}\n{r.stderr}"
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


def test_the_exit_hook_skips_a_tcp_transport_that_became_a_shell() -> None:
    """A `tcp.Transport` kept after `into_sender()` holds no connection:
    with its shell closed, the hook has nothing to fire and exit is free."""
    pytest.importorskip("tstrans.tcp", exc_type=ImportError)
    r = _run(
        """
        import socket
        from tstrans import tcp
        from tstrans._native import _fire_cancel_sources_at_exit

        listener = tcp.Listener.builder().bind("127.0.0.1:0").build()
        client = socket.create_connection(("127.0.0.1", listener.local_port()), timeout=5.0)
        accepted = listener.accept_blocking()
        accepted.into_sender().close()
        listener.close()
        client.close()
        # `accepted` is still referenced here.
        print("HOOK=%d" % _fire_cancel_sources_at_exit(), flush=True)
        """,
        timeout=20.0,
        what=" with a converted transport kept",
    )
    assert "HOOK=0" in r.stdout, f"{r.stdout}\n{r.stderr}"
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


def test_the_exit_hook_reports_an_unclosed_shell() -> None:
    """The counterpart: an open shell IS fired, so `HOOK=0` above is the
    filter working, not the hook being blind."""
    r = _run(
        """
        import tstrans.srt as srt
        from tstrans._native import _fire_cancel_sources_at_exit

        lst = srt.Builder("srt://127.0.0.1:0?mode=listener").listen()
        print("HOOK=%d" % _fire_cancel_sources_at_exit(), flush=True)
        """,
        timeout=20.0,
        what=" with an unclosed listener",
    )
    fired = [line for line in r.stdout.splitlines() if line.startswith("HOOK=")]
    assert fired, f"{r.stdout}\n{r.stderr}"
    assert int(fired[0].split("=")[1]) >= 1, f"{r.stdout}\n{r.stderr}"
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


def test_exit_is_clean_with_a_thread_parked_in_the_first_accept() -> None:
    """`Receiver.open` in listener mode parks inside libsrt's `accept()`
    before returning anything the caller could cancel. Without
    `util::register_accept_slot` the exit hook has nothing to fire and
    `srt_cleanup` deadlocks joining `SRT:GC` — this is the hang the exit
    hook exists to prevent, and one no user-visible handle reaches
    unless the open was given an `OpenCancel`."""
    r = _run(PARKED_IN_FROM_URL, what=" with a thread parked in open's first accept")
    assert "PARKED" in r.stdout, r.stderr
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


def test_the_exit_hook_sees_the_first_accept_slot() -> None:
    """The registration half of the test above: the slot a parked `open`
    is blocked on IS in the exit registry, so the hook reports firing it."""
    r = _run(
        PARKED_IN_FROM_URL
        + """
    from tstrans._native import _fire_cancel_sources_at_exit
    print("HOOK=%d" % _fire_cancel_sources_at_exit(), flush=True)
""",
        what=" with a thread parked in open's first accept",
    )
    fired = [line for line in r.stdout.splitlines() if line.startswith("HOOK=")]
    assert fired, f"{r.stdout}\n{r.stderr}"
    assert int(fired[0].split("=")[1]) >= 1, f"{r.stdout}\n{r.stderr}"
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


# A daemon thread parked in a native call that is NOT in the exit registry
# (`next_publisher` wakes on its own every 1 s slice) and wakes after
# interpreter finalisation began. The open SRT listener holds the process in
# the C `atexit` phase (`srt_cleanup`) for about a second, which is the
# window in which that wake lands.
SCRIPT_DAEMON_WAKES_AFTER_FINALIZE = """
    import threading, time
    import tstrans.srt as srt
    from tstrans.rtp import RtspServer, RtspServerConfig

    lst = srt.Builder("srt://127.0.0.1:0?mode=listener").listener().listen()
    server = RtspServer.start(
        RtspServerConfig(bind_addr="127.0.0.1:0", accept_unregistered_publishers=True)
    )
    entered = threading.Event()

    def park():
        entered.set()
        server.next_publisher(None)

    threading.Thread(target=park, daemon=True).start()
    entered.wait()
    time.sleep(0.3)
"""


def test_exit_with_a_daemon_thread_waking_after_finalize_is_clean() -> None:
    """A daemon thread parked in a native call that wakes after interpreter
    finalisation began must park, not re-take the GIL: before the fix the
    forced thread exit crossed PyO3's trampoline and glibc aborted (134)."""
    r = _run(SCRIPT_DAEMON_WAKES_AFTER_FINALIZE, timeout=30.0, what=" with a daemon thread waking after finalize")
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr[-800:]}"


# An `atexit` handler registered BEFORE `import tstrans` runs AFTER the
# tstrans exit hook (handlers run last-in-first-out). One that joins a
# worker the hook woke must still complete: the woken worker parks only for
# a bounded time, then returns and raises like any cancelled call.
SCRIPT_EARLIER_ATEXIT_JOINS_WOKEN_WORKER = """
    import atexit, threading

    workers = []
    atexit.register(lambda: [t.join() for t in workers])

    import tstrans.srt as srt

    lst = srt.Builder("srt://127.0.0.1:0?mode=listener").listen()
    entered = threading.Event()

    def park():
        entered.set()
        try:
            lst.accept()
        except Exception:
            pass

    t = threading.Thread(target=park, daemon=True)
    workers.append(t)
    t.start()
    entered.wait()
    for _ in range(20):
        threading.Event().wait(0.01)  # hand the GIL over so accept() parks
"""


def test_an_earlier_registered_atexit_join_of_a_woken_worker_completes() -> None:
    """The exit hook wakes the worker parked in `accept()`; an earlier
    `atexit` handler then joins it. The bounded park lets the worker return,
    so the join completes and the process exits 0 instead of hanging."""
    r = _run(
        SCRIPT_EARLIER_ATEXIT_JOINS_WOKEN_WORKER,
        timeout=20.0,
        what=" with an earlier-registered atexit joining a woken worker",
    )
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr[-800:]}"


SCRIPT_EARLIER_ATEXIT_JOINS_PARKED_NEXT_PUBLISHER = """
    import atexit, threading

    workers = []
    atexit.register(lambda: [t.join() for t in workers])

    from tstrans.rtp import RtspServer, RtspServerConfig

    server = RtspServer.start(RtspServerConfig(bind_addr="127.0.0.1:0", accept_unregistered_publishers=True))
    entered = threading.Event()

    def park():
        entered.set()
        try:
            server.next_publisher(None)
        except Exception:
            pass

    t = threading.Thread(target=park, daemon=True)
    workers.append(t)
    t.start()
    entered.wait()
    for _ in range(20):
        threading.Event().wait(0.01)
"""


def test_an_earlier_registered_atexit_join_of_a_parked_next_publisher_completes() -> None:
    """The exit hook must fire the server's hard cancel, which ends the parked
    `next_publisher(None)` with SHUTDOWN; the woken worker returns after its
    bounded park and the earlier `atexit` join completes (exit 0, not a hang)."""
    r = _run(
        SCRIPT_EARLIER_ATEXIT_JOINS_PARKED_NEXT_PUBLISHER,
        timeout=20.0,
        what=" with an earlier-registered atexit joining a parked next_publisher",
    )
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr[-800:]}"


# A managed `from_url` parks in its first accept before any Python handle
# exists. The exit hook must still reach that accept, or an earlier
# `atexit` handler joining the worker hangs the exit.
SCRIPT_EARLIER_ATEXIT_JOINS_MANAGED_FIRST_ACCEPT = """
    import atexit, threading

    workers = []
    atexit.register(lambda: [t.join() for t in workers])

    import tstrans.srt as srt

    entered = threading.Event()

    def park():
        entered.set()
        try:
            srt.{cls}.from_url("srt://127.0.0.1:0?mode=listener")
            print("OPENED", flush=True)
        except Exception as e:
            print("RAISED", type(e).__name__, e.kind.name, flush=True)

    t = threading.Thread(target=park, daemon=True)
    workers.append(t)
    t.start()
    entered.wait()
    for _ in range(20):
        threading.Event().wait(0.01)  # hand the GIL over so the accept parks
"""


@pytest.mark.parametrize("cls", ["ManagedReceiver", "ManagedDemuxReceiver"])
def test_an_earlier_atexit_join_of_a_managed_first_accept_completes(cls: str) -> None:
    """The exit hook wakes a managed `from_url` parked in its first accept;
    an earlier `atexit` handler then joins the worker and the process exits 0."""
    r = _run(
        SCRIPT_EARLIER_ATEXIT_JOINS_MANAGED_FIRST_ACCEPT.replace("{cls}", cls),
        timeout=20.0,
        what=f" with {cls}.from_url parked in its first accept",
    )
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr[-800:]}"
    assert "RAISED SrtError CLOSED" in r.stdout, f"{r.stdout}\n{r.stderr[-800:]}"


# The same first accepts, given an `OpenCancel` that nobody cancels: the
# open's slot is still the one registered with the exit hook, so the hook
# still ends the accept.
SCRIPT_EARLIER_ATEXIT_JOINS_FIRST_ACCEPT_WITH_OPEN_CANCEL = """
    import atexit, threading

    workers = []
    atexit.register(lambda: [t.join() for t in workers])

    import tstrans.srt as srt
    from tstrans import shells

    oc = shells.OpenCancel()
    entered = threading.Event()

    def park():
        entered.set()
        try:
            {call}("srt://127.0.0.1:0?mode=listener", cancel=oc)
            print("OPENED", flush=True)
        except Exception as e:
            print("RAISED", type(e).__name__, e.kind.name, "object cancelled:", oc.is_cancelled(), flush=True)

    t = threading.Thread(target=park, daemon=True)
    workers.append(t)
    t.start()
    entered.wait()
    for _ in range(20):
        threading.Event().wait(0.01)  # hand the GIL over so the accept parks
"""


@pytest.mark.parametrize("call", ["shells.Receiver.open", "srt.ManagedDemuxReceiver.from_url"])
def test_the_exit_hook_ends_a_first_accept_given_an_open_cancel(call: str) -> None:
    """The exit hook wakes a first accept parked with `cancel=`; an earlier
    `atexit` handler joins the worker, which saw CLOSED with the object
    itself never cancelled, and the process exits 0."""
    r = _run(
        SCRIPT_EARLIER_ATEXIT_JOINS_FIRST_ACCEPT_WITH_OPEN_CANCEL.replace("{call}", call),
        timeout=20.0,
        what=f" with {call} parked in its first accept with cancel=",
    )
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr[-800:]}"
    assert "RAISED SrtError CLOSED object cancelled: False" in r.stdout, f"{r.stdout}\n{r.stderr[-800:]}"


# The hook drains the registry once. A shell opened after that drain must be
# born cancelled, or nothing ever fires it. The hook runs on the main thread
# here, so `accept()` raises instead of parking for the bounded exit window.
SCRIPT_SOURCE_REGISTERED_AFTER_THE_HOOK = """
    from tstrans._native import _fire_cancel_sources_at_exit
    import tstrans.srt as srt

    _fire_cancel_sources_at_exit()  # the hook has run
    lst = srt.Builder("srt://127.0.0.1:0?mode=listener").listen()
    print("LATCHED", lst.cancel_handle().is_cancelled())
    try:
        lst.accept()  # must not park: born cancelled
        print("ACCEPTED")
    except Exception as e:
        print("REFUSED", type(e).__name__)
"""


def test_a_source_registered_after_the_exit_hook_is_born_cancelled() -> None:
    r = _run(
        SCRIPT_SOURCE_REGISTERED_AFTER_THE_HOOK,
        timeout=20.0,
        what=" with a listener opened after the exit hook ran",
    )
    # The latch, not just any accept() error, is what refused the call.
    assert "LATCHED True" in r.stdout, f"{r.stdout}\n{r.stderr[-800:]}"
    assert "REFUSED SrtError" in r.stdout, f"{r.stdout}\n{r.stderr[-800:]}"
    assert r.returncode == 0
