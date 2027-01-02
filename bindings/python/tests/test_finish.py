"""`MuxSender.finish()` parity: drain, report, close.

`close()` is cancel-first and abandons whatever the muxer still holds;
`finish()` is the counterpart that drains: it writes to the live transport,
raises the error that says why something was left, then closes. These tests pin the three
observable halves of that contract on all three Python mux-sender classes:

* `finish()` returns `None` on a healthy sender and leaves it closed
  (`is_alive()` is `False` where the class exposes it),
* a second `finish()` after one that succeeded is quiet (no raise), and
* a send after `finish()` raises the transport's `CLOSED` kind.

The loopback fixtures are the ones `test_cross_thread_close.py` already
uses: a listener-mode `shells.Receiver` that never reads (so libsrt's own send
buffer absorbs the payload and the drain has nothing to report), and a bound
UDP sink for RTP (so a connected sender never sees ECONNREFUSED). Nothing
here parks, so no test needs a watchdog.
"""

from __future__ import annotations

from tstrans import shells
import socket
import threading
import time

import pytest

from _builders.mux_programs import video_only_program as _video_only_program
from _builders.ports import free_udp_port as _free_udp_port

NAL_IDR = b"\x00\x00\x00\x01\x65\xBB"


def _srt_listener_peer(port: int):
    """Listener-mode `shells.Receiver` accepted on a side thread.

    Mirrors `test_cross_thread_close._srt_mux_sender_with_silent_peer`, but
    returns the accept box so the caller can build either mux-sender class
    against it.
    """
    import tstrans.srt as srt

    box: list[object] = []
    errs: list[BaseException] = []

    def accept_worker() -> None:
        try:
            box.append(shells.Receiver.open(f"srt://:{port}?mode=listener"))
        except BaseException as exc:  # noqa: BLE001
            errs.append(exc)

    t = threading.Thread(target=accept_worker, daemon=True)
    t.start()
    time.sleep(0.1)
    return box, errs, t


def test_srt_mux_sender_finish_closes_and_is_idempotent() -> None:
    import tstrans.srt as srt
    from tstrans.exceptions import SrtError, SrtErrorKind
    from tstrans.mpegts import Pts90khz

    port = _free_udp_port()
    box, errs, t = _srt_listener_peer(port)
    tx = shells.MuxSender.open(
        f"srt://127.0.0.1:{port}?mode=caller", _video_only_program()
    )
    t.join(5.0)
    if errs or not box:
        tx.close()
        pytest.fail(f"srt listener did not accept: {errs!r}")

    try:
        tx.send_video(NAL_IDR, pts=Pts90khz.from_raw(0), key_frame=True)
        assert tx.finish() is None
        assert not tx.is_alive()
        assert tx.finish() is None  # second finish: quiet
        with pytest.raises(SrtError) as ei:
            tx.send_video(NAL_IDR, pts=Pts90khz.from_raw(3000), key_frame=True)
        assert ei.value.kind == SrtErrorKind.CLOSED
    finally:
        tx.close()
        box[0].close()


def test_srt_sender_finish_without_a_linger_delivers_everything() -> None:
    port = _free_udp_port()
    box, errs, t = _srt_listener_peer(port)
    tx = shells.Sender.open(f"srt://127.0.0.1:{port}?mode=caller")
    t.join(5.0)
    if errs or not box:
        tx.close()
        pytest.fail(f"srt listener did not accept: {errs!r}")
    got = 0

    def read() -> None:
        nonlocal got
        try:
            while data := box[0].recv_bytes():
                got += len(data)
        except Exception:  # noqa: BLE001 - the sender's close ends the stream
            pass

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    ts = (bytes([0x47, 0x1F, 0xFF, 0x10]) + bytes(184)) * 700
    try:
        tx.send_bytes(ts)
        tx.finish()
        reader.join(20.0)
        assert not reader.is_alive()
        assert got == len(ts)
    finally:
        tx.close()
        box[0].close()


def test_srt_mux_sender_finish_after_close_is_quiet() -> None:
    """`finish()` on an already-`close()`d sender is a no-op, not a raise.

    `close()` empties the handle slot, so the binding sees
    `HandleState::Closed` rather than a live shell — the same "already
    finished" answer a second `finish()` gets from the shell itself.
    """
    import tstrans.srt as srt

    port = _free_udp_port()
    box, errs, t = _srt_listener_peer(port)
    tx = shells.MuxSender.open(
        f"srt://127.0.0.1:{port}?mode=caller", _video_only_program()
    )
    t.join(5.0)
    if errs or not box:
        tx.close()
        pytest.fail(f"srt listener did not accept: {errs!r}")

    try:
        tx.close()
        assert tx.finish() is None
    finally:
        box[0].close()


def test_srt_managed_mux_sender_finish_closes() -> None:
    import tstrans.srt as srt
    from tstrans.exceptions import SrtError, SrtErrorKind
    from tstrans.mpegts import Pts90khz

    port = _free_udp_port()
    box, errs, t = _srt_listener_peer(port)
    tx = srt.ManagedMuxSender.from_url(
        f"srt://127.0.0.1:{port}?mode=caller", _video_only_program()
    )
    t.join(5.0)
    if errs or not box:
        tx.close()
        pytest.fail(f"srt listener did not accept: {errs!r}")

    try:
        tx.send_video(NAL_IDR, pts=Pts90khz.from_raw(0), key_frame=True)
        assert tx.finish() is None
        assert not tx.is_alive()
        assert tx.finish() is None
        with pytest.raises(SrtError) as ei:
            tx.send_video(NAL_IDR, pts=Pts90khz.from_raw(3000), key_frame=True)
        assert ei.value.kind == SrtErrorKind.CLOSED
    finally:
        tx.close()
        box[0].close()


def test_rtp_mux_sender_finish_closes() -> None:
    import tstrans.rtp as rtp
    from tstrans.exceptions import RtpError, RtpErrorKind
    from tstrans.mpegts import Pts90khz

    sink = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sink.bind(("127.0.0.1", 0))
    port = sink.getsockname()[1]
    try:
        tx = shells.MuxSender.open(f"rtp://127.0.0.1:{port}", _video_only_program())
        try:
            tx.send_video(NAL_IDR, pts=Pts90khz.from_raw(0), key_frame=True)
            assert tx.finish() is None
            assert tx.finish() is None
            with pytest.raises(RtpError) as ei:
                tx.send_video(NAL_IDR, pts=Pts90khz.from_raw(3000), key_frame=True)
            assert ei.value.kind == RtpErrorKind.CLOSED
        finally:
            tx.close()
    finally:
        sink.close()


def test_finish_after_a_send_met_the_loss_raises_broken() -> None:
    """The send that met the loss reports it, and so does `finish()`, with
    what was not sent; the sender has then ended."""
    from tstrans.exceptions import TcpError, TcpErrorKind

    ts = (bytes([0x47, 0x1F, 0xFF, 0x10]) + bytes(184)) * 7
    with socket.create_server(("127.0.0.1", 0)) as server:
        with shells.Sender.open(f"tcp://127.0.0.1:{server.getsockname()[1]}") as tx:
            server.accept()[0].close()
            deadline = time.monotonic() + 20.0
            with pytest.raises(TcpError) as ei:
                while time.monotonic() < deadline:
                    tx.send_bytes(ts)
                    time.sleep(0.005)
            assert ei.value.kind == TcpErrorKind.BROKEN
            with pytest.raises(TcpError, match="1 bundle was not sent") as ei:
                tx.finish()
            assert ei.value.kind == TcpErrorKind.BROKEN
            with pytest.raises(TcpError) as ei:
                tx.finish()
            assert ei.value.kind == TcpErrorKind.CLOSED
