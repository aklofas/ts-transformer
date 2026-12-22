"""tstrans.rtp — publishing to an RTSP server: `RtspClient.push`,
`PushDescription`, `RtspPushSession`, `RtspPushStats`.

Covers:
- An MPEG-TS push, through a `MuxSender` and directly, reaching a publish
  mount of the library's own `RtspServer`; an H.264 + KLV push whose mount
  aligns the two tracks by the sender reports.
- The ends of a session: the `with` exit (drains, then TEARDOWN), a
  reporting `teardown()` against a server that refuses it, a cancel or a
  `close()` from another thread while a send is parked, collection.
- The refusals: calls after `close()`, a wrong-track or empty unit, a
  conversion of an elementary push, a refused program config, H.265 (the
  library's server answers `415`), UDP and RTSP 2.0.

The servers that misbehave are plain sockets speaking RTSP by hand. Every
wait has a deadline and every parked call has a rescue path, so a
regression fails instead of hanging the suite.
"""

from __future__ import annotations

import base64
import gc
import ipaddress
import os
import socket
import struct
import subprocess
import sys
import textwrap
import threading
import time
from typing import Any, Callable, Optional

import pytest

from tstrans.exceptions import (
    MuxError,
    MuxErrorKind,
    RtpError,
    RtpErrorKind,
    RtspError,
    RtspErrorKind,
)
from tstrans.mpegts import DemuxEvent, Pts90khz
from tstrans.rtp import (
    ClockAlignment,
    PublishShape,
    PushDescription,
    RtspCancelHandle,
    RtspClient,
    RtspClientConfig,
    RtspPushSession,
    RtspPushStats,
    RtspServer,
    RtspServerConfig,
    RtspVersion,
    TransportPref,
)
from tstrans.shells import EndReason, MuxSender, Sender

from _builders.mux_programs import masquerade_program, video_only_program
from _builders.hang_deadline import call_with_hang_deadline
from _builders.native_hooks import rtp_hook
from _builders.wait import wait_until
import tstrans

TS_PACKET = bytes([0x47, 0x1F, 0xFF, 0x10]) + b"\xff" * 184
TS_BUNDLE = TS_PACKET * 7  # 1316 bytes: the largest `send_ts` payload

# An H.264 SPS and PPS the library's server parses (Baseline, 160x120).
SPS = base64.b64decode("Z/QADJGWgUH7ARAAAAMAEAAAAwHg8UKq")
PPS = base64.b64decode("aM4PGSA=")
START = b"\x00\x00\x00\x01"
KLV_UNIT = bytes([0x06, 0x0E, 0x2B, 0x34, 0x02, 0x0B, 0x01, 0x01]) + bytes(9)

# Bounded waits. Generous: they only ever expire on a regression.
WAIT_S = 5.0


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------


def _start_server() -> RtspServer:
    return RtspServer.start(
        RtspServerConfig(bind_addr="127.0.0.1:0", graceful_shutdown_drain_ms=50)
    )


def _url(server: RtspServer, path: str) -> str:
    addr = server.local_addr()
    assert addr is not None
    return f"rtsp://127.0.0.1:{addr[1]}{path}"


def _access_unit(i: int) -> bytes:
    """Access unit `i` in Annex B form: a key frame with its parameter sets
    first, then P slices large enough to be fragmented."""
    slice_nal = bytes([0x65 if i == 0 else 0x41]) + bytes(
        (k % 250) + 1 for k in range(3000)
    )
    nals = [SPS, PPS, slice_nal] if i == 0 else [slice_nal]
    return b"".join(START + n for n in nals)


class ScriptedRecordServer:
    """One connection, RTSP spoken by hand: ANNOUNCE, SETUP and RECORD are
    answered `200`, TEARDOWN with `teardown_status`, anything else `200`.
    Interleaved frames are read and dropped; `rtp_frames` counts those on
    an even (RTP) channel. With `stop_reading`, nothing more is read after
    the RECORD reply, so the client's writes back up, until
    `read_to_the_end()`. With `answer_pause`
    false a PAUSE is read and never answered. `after_record(conn)`, when
    given, runs on the server's thread right after the RECORD reply."""

    def __init__(
        self,
        *,
        teardown_status: int = 200,
        stop_reading: bool = False,
        answer_pause: bool = True,
        after_record: Optional[Callable[[socket.socket], None]] = None,
    ) -> None:
        self.teardown_status = teardown_status
        self.stop_reading = stop_reading
        self.answer_pause = answer_pause
        self.after_record = after_record
        self.methods: list[str] = []
        self.rtp_frames = 0
        # The client's address, as the accepted connection names it.
        self.client_addr: Optional[tuple] = None
        self.done = threading.Event()
        self.drain = threading.Event()
        # How the server's reading ended: "a clean end", "a reset", or None.
        self.ended: Optional[str] = None
        self.lsock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        if stop_reading:
            # A small window, inherited by the accepted socket: the client's
            # writes back up after a few kilobytes on the server's side.
            self.lsock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        self.lsock.bind(("127.0.0.1", 0))
        self.lsock.listen(1)
        self.lsock.settimeout(WAIT_S)
        self.url = f"rtsp://127.0.0.1:{self.lsock.getsockname()[1]}/cam"
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self) -> None:
        try:
            conn, _ = self.lsock.accept()
        except OSError:
            return
        self.client_addr = conn.getpeername()
        conn.settimeout(0.05)
        buf = b""
        try:
            while not self.done.is_set():
                if self.stop_reading and "RECORD" in self.methods:
                    if self.drain.is_set():
                        self.ended = self._read_to_the_end(conn)
                        return
                    self.done.wait(0.05)
                    continue
                try:
                    chunk = conn.recv(65536)
                except socket.timeout:
                    continue
                if not chunk:
                    self.ended = "a clean end"
                    return
                buf += chunk
                buf = self._answer(conn, buf)
        except ConnectionResetError:
            self.ended = "a reset"
        except OSError:
            return
        finally:
            conn.close()

    def _answer(self, conn: socket.socket, buf: bytes) -> bytes:
        """Answer every whole request in `buf`; return what is left."""
        while buf:
            if buf[:1] == b"$":
                if len(buf) < 4:
                    return buf
                size = 4 + int.from_bytes(buf[2:4], "big")
                if len(buf) < size:
                    return buf
                if buf[1] % 2 == 0:
                    self.rtp_frames += 1
                buf = buf[size:]
                continue
            end = buf.find(b"\r\n\r\n")
            if end < 0:
                return buf
            head = buf[:end].decode(errors="replace")
            length = 0
            headers: dict[str, str] = {}
            for line in head.split("\r\n")[1:]:
                k, _, v = line.partition(":")
                headers[k.strip().lower()] = v.strip()
            length = int(headers.get("content-length", "0"))
            if len(buf) < end + 4 + length:
                return buf
            buf = buf[end + 4 + length :]
            method = head.split(" ", 1)[0]
            self.methods.append(method)
            if method == "PAUSE" and not self.answer_pause:
                continue
            status = self.teardown_status if method == "TEARDOWN" else 200
            reply = f"RTSP/1.0 {status} X\r\nCSeq: {headers.get('cseq', '0')}\r\nSession: 1234ABCD\r\n"
            if method == "SETUP":
                reply += f"Transport: {headers.get('transport', '')}\r\n"
            conn.sendall((reply + "\r\n").encode())
            if method == "RECORD" and self.after_record is not None:
                self.after_record(conn)
        return buf

    def _read_to_the_end(self, conn: socket.socket) -> Optional[str]:
        """Read and answer nothing until the connection ends."""
        deadline = time.monotonic() + 2 * WAIT_S
        while time.monotonic() < deadline:
            try:
                if not conn.recv(65536):
                    return "a clean end"
            except socket.timeout:
                continue
            except ConnectionResetError:
                return "a reset"
        return None

    def read_to_the_end(self) -> Optional[str]:
        """How the server's reading ended; a server that stopped reading
        after RECORD first reads to the end of the connection."""
        self.drain.set()
        self.thread.join(3 * WAIT_S)
        return self.ended

    def close(self) -> None:
        self.done.set()
        self.thread.join(WAIT_S)
        self.lsock.close()


def _tcp_row_state(local: tuple, remote: tuple) -> Optional[int]:
    """The state of this process's IPv4 connection from `local` to `remote`
    in `/proc/self/net/tcp`, None once it is gone."""
    def hexport(addr: tuple) -> str:
        return ":%04X" % addr[1]

    with open("/proc/self/net/tcp") as f:
        for line in f.readlines()[1:]:
            fields = line.split()
            if fields[1].endswith(hexport(local)) and fields[2].endswith(hexport(remote)):
                return int(fields[3], 16)
    return None


FIN_WAIT1 = 0x04


def _wait_row_gone(local: tuple, remote: tuple) -> None:
    """Wait until the client's socket is gone, as a reset leaves it; a row
    in FIN_WAIT1 (closed in order with bytes unsent) fails at once."""
    deadline = time.monotonic() + WAIT_S
    while True:
        state = _tcp_row_state(local, remote)
        if state is None:
            return
        assert state != FIN_WAIT1, "closed in order (FIN_WAIT1)"
        assert time.monotonic() < deadline, f"the client's socket stayed: {state:#04x}"
        time.sleep(0.005)


def _steady_unsent(local: tuple, remote: tuple) -> None:
    """Wait until the client's tx_queue is above 0 and steady (three reads
    20 ms apart)."""
    def tx_queue() -> int:
        with open("/proc/self/net/tcp") as f:
            for line in f.readlines()[1:]:
                fields = line.split()
                if fields[1].endswith(":%04X" % local[1]) and fields[2].endswith(
                    ":%04X" % remote[1]
                ):
                    return int(fields[4].split(":")[0], 16)
        raise AssertionError("no row for the client's socket")

    deadline = time.monotonic() + WAIT_S
    last, steady = tx_queue(), 0
    while steady < 3:
        assert time.monotonic() < deadline, f"tx_queue never above 0 and steady: {last}"
        time.sleep(0.02)
        now = tx_queue()
        steady = steady + 1 if now > 0 and now == last else 0
        last = now


class _Side:
    """A call run on a daemon thread; `outcome()` waits for it (bounded) and
    returns the exception it raised, or `None`."""

    def __init__(self, call: Callable[[], Any]) -> None:
        self.exc: Optional[BaseException] = None
        self.returned: Any = None

        def run() -> None:
            try:
                self.returned = call()
            except BaseException as e:  # noqa: BLE001
                self.exc = e

        self.thread = threading.Thread(target=run, daemon=True)
        self.thread.start()

    def outcome(self) -> Optional[BaseException]:
        self.thread.join(WAIT_S)
        assert not self.thread.is_alive(), "the call did not return"
        return self.exc


def _push_until_parked(push: RtspPushSession) -> dict[str, Any]:
    """Send on a daemon thread until a send has not returned for 300 ms (it
    is parked: the server stopped reading). The dict receives `exc` and
    `returned_at` when the parked send ends."""
    state: dict[str, Any] = {"sent": 0}
    ended = threading.Event()

    def run() -> None:
        try:
            while True:
                push.send_ts(TS_BUNDLE)
                state["sent"] += 1
        except BaseException as e:  # noqa: BLE001
            state["exc"] = e
            state["returned_at"] = time.monotonic()
        finally:
            ended.set()

    state["thread"] = threading.Thread(target=run, daemon=True)
    state["ended"] = ended
    state["thread"].start()
    deadline = time.monotonic() + WAIT_S
    last, last_change = -1, time.monotonic()
    while time.monotonic() < deadline and not ended.is_set():
        now = state["sent"]
        if now != last:
            last, last_change = now, time.monotonic()
        elif time.monotonic() - last_change >= 0.3:
            return state
        ended.wait(0.02)
    raise AssertionError(f"the send never parked: {state!r}")


def _sndbuf_of_socket_at(addr: tuple) -> int:
    """`SO_SNDBUF` of this process's socket whose local address is `addr`,
    found by duplicating each descriptor the process holds."""
    for name in os.listdir("/dev/fd"):
        try:
            dup = os.dup(int(name))
        except (OSError, ValueError):
            continue
        try:
            sock = socket.socket(fileno=dup)
        except OSError:
            os.close(dup)
            continue
        with sock:
            try:
                if sock.getsockname() == addr:
                    return sock.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)
            except OSError:
                continue
    raise AssertionError(f"no socket of this process is bound to {addr}")


def _sndbuf_after_asking(size: int) -> tuple[int, int]:
    """A fresh socket's `SO_SNDBUF` before and after a request for `size`
    (kernels differ: Linux doubles the request), the control the client's
    socket is compared with."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as control:
        default = control.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)
        control.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, size)
        return default, control.getsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF)


@pytest.mark.skipif(
    sys.platform == "win32", reason="reads the client's socket through its descriptor"
)
def test_sndbuf_sizes_the_clients_control_socket() -> None:
    default, sized = _sndbuf_after_asking(65536)
    assert default != sized, "a 64 KiB request must be distinguishable from the default"
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=65536), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        assert server.client_addr is not None
        assert _sndbuf_of_socket_at(server.client_addr) == sized
        push.cancel_handle().cancel()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
    finally:
        server.close()
        push.close()


# ---------------------------------------------------------------------------
# Against the library's own server
# ---------------------------------------------------------------------------


def test_mp2t_push_through_mux_sender_reaches_the_mount() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        rx = mount.into_demux_receiver()
        watchdog = threading.Timer(10.0, mount.cancel)
        watchdog.start()
        try:
            push = RtspClient.push(
                RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
            )
            assert isinstance(push, RtspPushSession)
            info = mount.publisher()
            assert info is not None and info.shape is PublishShape.MP2T
            sender = push.into_mux_sender(video_only_program())
            assert isinstance(sender, MuxSender)
            for i in range(30):
                sender.send_video(
                    START + bytes([0x65 if i == 0 else 0x41]) + bytes(range(1, 200)),
                    pts=Pts90khz.from_raw(i * 3003),
                    key_frame=(i == 0),
                )
            video = None
            for ev in rx:
                if isinstance(ev, DemuxEvent.Video):
                    video = ev
                    break
            assert video is not None
            assert START + b"\x65" in video.raw, video.raw[:16].hex()
            sender.close()
            # Closing the sender closes the push: the mount is free again.
            assert wait_until(lambda: mount.publisher() is None, WAIT_S)
            # The session gave its push to the sender.
            with pytest.raises(RtpError) as ei:
                push.send_ts(TS_BUNDLE)
            assert ei.value.kind is RtpErrorKind.CLOSED
        finally:
            watchdog.cancel()
            rx.close()


def test_h264_klv_push_reaches_the_mount_with_sender_report_alignment() -> None:
    units = 30
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        desc = PushDescription.h264([SPS, PPS], klv=True)
        with RtspClient.push(RtspClientConfig(_url(server, "/cam")), desc) as push:
            info = mount.publisher()
            assert info is not None
            assert info.shape is PublishShape.ELEMENTARY and info.klv is True
            for i in range(units):
                pts = Pts90khz.from_raw(i * 3003)
                push.send_video(_access_unit(i), pts=pts)
                push.send_klv(KLV_UNIT + bytes([i]), pts=pts)
            # The last access unit is held until the next one starts.
            assert wait_until(
                lambda: mount.stats().aus_emitted >= units - 1
                and mount.stats().klv_units_emitted >= units - 1, WAIT_S
            ), mount.stats()
            s = mount.stats()
            assert s.malformed_packets == 0
            assert s.alignment is ClockAlignment.SENDER_REPORT
            assert s.alignment_steps == 0


def test_with_exit_drains_and_closes() -> None:
    bundles = 200
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        with RtspClient.push(
            RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
        ) as push:
            assert push.session_id
            handle = push.cancel_handle()
            for _ in range(bundles):
                push.send_ts(TS_BUNDLE)
        # Every queued packet was written before the TEARDOWN.
        assert wait_until(lambda: mount.stats().rtp_packets_received == bundles, WAIT_S), mount.stats()
        assert mount.stats().malformed_packets == 0
        assert wait_until(lambda: mount.publisher() is None, WAIT_S)
        # The closed client's cancel is set, as for every closed client.
        assert handle.is_cancelled()


def test_stats_counts_packets_and_reports() -> None:
    with _start_server() as server:
        server.add_publish_mount("/cam")
        with RtspClient.push(
            RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
        ) as push:
            s0 = push.stats()
            assert isinstance(s0, RtspPushStats)
            assert (s0.packets_sent, s0.bytes_sent, s0.sender_reports_sent) == (0, 0, 0)
            for _ in range(10):
                push.send_ts(TS_BUNDLE)
            s = push.stats()
            assert s.packets_sent == 10
            assert s.bytes_sent == 10 * (12 + len(TS_BUNDLE))
            # One sender report goes ahead of the track's first packet.
            assert s.sender_reports_sent >= 1
            for name in (
                "receiver_reports",
                "fraction_lost_q8",
                "cumulative_lost",
                "frames_dropped_inbound",
                "frames_dropped_at_close",
                "undelivered_bytes",
            ):
                assert isinstance(getattr(s, name), int), name
            assert "packets_sent=10" in repr(s)
            assert push.is_session_alive()


def test_close_while_stats_is_read_does_not_cancel() -> None:
    """Reads from other threads never make a `teardown()` cancel: `stats()`
    takes no lock, and `is_session_alive()` holds the session's lock only
    for a peek, which a `teardown()` that finds it held waits out instead of
    cancelling the session, so the queued media is written and the
    TEARDOWN is answered. Threads read both in a loop through every round,
    so some teardowns meet a held lock (4000 rounds, or 5 s of them on a
    slow machine)."""
    rounds, bundles, readers = 4000, 50, 3
    give_up = time.monotonic() + 5.0
    with _start_server() as server:
        for r in range(rounds):
            if time.monotonic() > give_up:
                break
            mount = server.add_publish_mount(f"/cam{r}")
            push = RtspClient.push(
                RtspClientConfig(_url(server, f"/cam{r}")), PushDescription.mp2t()
            )
            stop = threading.Event()

            def read_stats(push: RtspPushSession, stop: threading.Event) -> None:
                while not stop.is_set():
                    try:
                        push.stats()
                        push.is_session_alive()
                    except RtspError:
                        return  # the session closed under the loop

            threads = [
                threading.Thread(target=read_stats, args=(push, stop), daemon=True)
                for _ in range(readers)
            ]
            for t in threads:
                t.start()
            try:
                for _ in range(bundles):
                    push.send_ts(TS_BUNDLE)
                # Returns only when the server answered the TEARDOWN `2xx`
                # on a push that was not cancelled.
                push.teardown()
            finally:
                stop.set()
                for t in threads:
                    t.join(WAIT_S)
                push.close()
            assert not any(t.is_alive() for t in threads), f"a stats() reader hung in round {r}"
            assert wait_until(
                lambda: mount.stats().rtp_packets_received == bundles, WAIT_S
            ), (r, mount.stats())
            assert wait_until(lambda: mount.publisher() is None, WAIT_S), r


def test_pause_then_resume_against_the_library_server() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        with RtspClient.push(
            RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
        ) as push:
            push.send_ts(TS_BUNDLE)
            push.pause()
            # The pause wrote the queued media first.
            assert wait_until(lambda: mount.stats().rtp_packets_received == 1, WAIT_S), mount.stats()
            with pytest.raises(RtspError) as ei:
                push.pause()  # already paused: refused locally
            assert ei.value.kind is RtspErrorKind.PROTOCOL
            push.resume()
            with pytest.raises(RtspError) as ei:
                push.resume()  # not paused
            assert ei.value.kind is RtspErrorKind.PROTOCOL
            push.send_ts(TS_BUNDLE)
            assert wait_until(lambda: mount.stats().rtp_packets_received == 2, WAIT_S), mount.stats()
            assert push.is_session_alive()


def test_calls_after_close_raise_closed() -> None:
    with _start_server() as server:
        server.add_publish_mount("/cam")
        push = RtspClient.push(
            RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
        )
        sid = push.session_id
        push.send_ts(TS_BUNDLE)
        push.close()
        push.close()  # idempotent
        assert push.session_id == sid
        # The liveness probe answers, as every probe does on a closed object.
        assert push.is_session_alive() is False
        for send in (
            lambda: push.send_ts(TS_BUNDLE),
            lambda: push.send_video(START + b"\x65\x00", pts=Pts90khz.from_raw(0)),
            lambda: push.send_klv(KLV_UNIT, pts=Pts90khz.from_raw(0)),
        ):
            with pytest.raises(RtpError) as rtp_ei:
                send()
            assert rtp_ei.value.kind is RtpErrorKind.CLOSED
        # The counters and the end are read without the session: the last
        # values after close.
        assert push.stats().packets_sent == 1
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN
        for call in (
            push.pause,
            push.resume,
            push.teardown,
            push.cancel_handle,
            push.into_sender,
            lambda: push.into_mux_sender(video_only_program()),
        ):
            with pytest.raises(RtspError) as ei:
                call()
            assert ei.value.kind is RtspErrorKind.CLOSED


def test_into_mux_sender_on_an_elementary_push_is_value_error_and_keeps_the_session() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        desc = PushDescription.h264([SPS, PPS])
        with RtspClient.push(RtspClientConfig(_url(server, "/cam")), desc) as push:
            with pytest.raises(ValueError):
                push.into_mux_sender(video_only_program())
            with pytest.raises(ValueError):
                push.into_sender()
            # Nothing was consumed: the session still sends.
            for i in range(3):
                push.send_video(_access_unit(i), pts=Pts90khz.from_raw(i * 3003))
            assert push.is_session_alive()
            assert wait_until(lambda: mount.stats().aus_emitted >= 2, WAIT_S), mount.stats()


def test_a_refused_program_config_keeps_the_session() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        push = RtspClient.push(RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t())
        with pytest.raises(MuxError) as ei:
            push.into_mux_sender(masquerade_program())
        assert ei.value.kind is MuxErrorKind.CONFIG_INVALID
        # Still the session's: it sends, and converts once the config is good.
        push.send_ts(TS_BUNDLE)
        assert wait_until(lambda: mount.stats().rtp_packets_received == 1, WAIT_S), mount.stats()
        sender = push.into_sender()
        assert isinstance(sender, Sender)
        sender.send_bytes(TS_BUNDLE)
        # The sender's close() cancels first and may drop a packet queued a
        # moment before: wait for it to arrive.
        assert wait_until(lambda: mount.stats().rtp_packets_received == 2, WAIT_S), mount.stats()
        sender.close()
        assert wait_until(lambda: mount.publisher() is None, WAIT_S)
        push.close()  # nothing left to close


def test_send_klv_without_a_klv_track_is_value_error() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        desc = PushDescription.h264([SPS, PPS])
        with RtspClient.push(RtspClientConfig(_url(server, "/cam")), desc) as push:
            with pytest.raises(ValueError, match="KLV"):
                push.send_klv(KLV_UNIT, pts=Pts90khz.from_raw(0))
            with pytest.raises(ValueError):
                push.send_video(b"", pts=Pts90khz.from_raw(0))
            with pytest.raises(ValueError):
                push.send_ts(TS_BUNDLE)
            # The refusals sent nothing and left the session open.
            assert push.stats().packets_sent == 0
            push.send_video(_access_unit(0), pts=Pts90khz.from_raw(0))
            push.send_video(_access_unit(1), pts=Pts90khz.from_raw(3003))
            assert wait_until(lambda: mount.stats().aus_emitted >= 1, WAIT_S), mount.stats()
        # On an MPEG-TS push the elementary calls name a track it lacks.
        with RtspClient.push(
            RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
        ) as push:
            with pytest.raises(ValueError):
                push.send_video(_access_unit(0), pts=Pts90khz.from_raw(0))
            with pytest.raises(ValueError):
                push.send_klv(KLV_UNIT, pts=Pts90khz.from_raw(0))


def test_from_key_frame_without_parameter_sets_is_value_error() -> None:
    with pytest.raises(ValueError):
        PushDescription.h264_from_key_frame(START + b"\x65\x00\x01")
    with pytest.raises(ValueError):
        PushDescription.h265_from_key_frame(START + b"\x26\x01\x00")
    desc = PushDescription.h264_from_key_frame(_access_unit(0), klv=True)
    assert isinstance(desc, PushDescription)


def test_h265_push_is_refused_415_by_the_library_server() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        desc = PushDescription.h265(b"\x40\x01\x0c", b"\x42\x01\x01", b"\x44\x01\xc0")
        with pytest.raises(RtspError) as ei:
            RtspClient.push(RtspClientConfig(_url(server, "/cam")), desc)
        assert ei.value.kind is RtspErrorKind.PROTOCOL
        assert "415" in str(ei.value)
        assert mount.publisher() is None


def test_transport_udp_is_unsupported_transport() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        cfg = RtspClientConfig(_url(server, "/cam"), transport_pref=TransportPref.UDP)
        with pytest.raises(RtspError) as ei:
            RtspClient.push(cfg, PushDescription.mp2t())
        assert ei.value.kind is RtspErrorKind.UNSUPPORTED_TRANSPORT
        assert wait_until(lambda: mount.publisher() is None, WAIT_S)


def test_a_transport_udp_url_is_unsupported_transport() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        cfg = RtspClientConfig(_url(server, "/cam?transport=udp"))
        with pytest.raises(RtspError) as ei:
            RtspClient.push(cfg, PushDescription.mp2t())
        assert ei.value.kind is RtspErrorKind.UNSUPPORTED_TRANSPORT
        assert wait_until(lambda: mount.publisher() is None, WAIT_S)


def test_rtsp_version_2_is_refused_locally() -> None:
    server = ScriptedRecordServer()
    try:
        cfg = RtspClientConfig(server.url, rtsp_version=RtspVersion.V2_0)
        with pytest.raises(RtspError) as ei:
            RtspClient.push(cfg, PushDescription.mp2t())
        assert ei.value.kind is RtspErrorKind.PROTOCOL
        # Refused before a request was written: the server's thread has read
        # the connection to its end, so a late request would be counted.
        server.thread.join(WAIT_S)
        assert not server.thread.is_alive(), "the client kept the connection"
        assert server.methods == []
    finally:
        server.close()


def test_a_gc_dropped_session_cancels() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        push: Optional[RtspPushSession] = RtspClient.push(
            RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t()
        )
        assert push is not None
        handle = push.cancel_handle()
        assert isinstance(handle, RtspCancelHandle)
        assert not handle.is_cancelled()
        push = None
        gc.collect()
        assert handle.is_cancelled()
        # The dropped client wrote its TEARDOWN: the mount is free.
        assert wait_until(lambda: mount.publisher() is None, WAIT_S)


# ---------------------------------------------------------------------------
# Against scripted servers
# ---------------------------------------------------------------------------


def test_teardown_reports_a_refused_teardown() -> None:
    server = ScriptedRecordServer(teardown_status=501)
    try:
        push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
        push.send_ts(TS_BUNDLE)
        with pytest.raises(RtspError) as ei:
            push.teardown()
        assert ei.value.kind is RtspErrorKind.PROTOCOL
        assert "501" in str(ei.value)
        assert server.methods[:3] == ["ANNOUNCE", "SETUP", "RECORD"]
        assert "TEARDOWN" in server.methods
        # The session is closed after a teardown, refused or not.
        push.close()
        with pytest.raises(RtpError) as rtp_ei:
            push.send_ts(TS_BUNDLE)
        assert rtp_ei.value.kind is RtpErrorKind.CLOSED
    finally:
        server.close()


def test_close_is_silent_about_a_refused_teardown() -> None:
    # The situation in which `teardown()` raises PROTOCOL: `close()`
    # returns `None` and raises nothing.
    server = ScriptedRecordServer(teardown_status=501)
    try:
        push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
        push.send_ts(TS_BUNDLE)
        assert push.close() is None
        assert "TEARDOWN" in server.methods
        assert server.rtp_frames == 1, "the RTP frame before the TEARDOWN"
        with pytest.raises(RtpError) as ei:
            push.send_ts(TS_BUNDLE)
        assert ei.value.kind is RtpErrorKind.CLOSED
    finally:
        server.close()


def test_cancel_from_a_second_thread_releases_a_parked_send_as_closed() -> None:
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        handle = push.cancel_handle()
        state = _push_until_parked(push)
        cancelled_at = time.monotonic()
        handle.cancel()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        assert state["returned_at"] - cancelled_at < 1.0
        exc = state["exc"]
        assert isinstance(exc, RtpError), exc
        assert exc.kind is RtpErrorKind.CLOSED
        # cancel_handle() answered while the send was parked; it still does.
        assert push.cancel_handle().is_cancelled()
    finally:
        server.close()
        push.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
def test_cancel_then_close_resets_a_push_the_server_does_not_read() -> None:
    """The caller's cancel with a send parked, then close(): the kernel
    holds bytes it has not sent, so the connection is reset."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        client, ours = server.client_addr, server.lsock.getsockname()
        assert client is not None
        _steady_unsent(client, ours)
        push.cancel_handle().cancel()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        push.close()
        _wait_row_gone(client, ours)
        assert server.read_to_the_end() == "a reset"
    finally:
        server.close()
        push.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
def test_a_collected_push_after_the_callers_cancel_is_reset() -> None:
    """A session collected after its caller's cancel ends as its close
    would: the connection is reset."""
    server = ScriptedRecordServer(stop_reading=True)
    push: Optional[RtspPushSession] = RtspClient.push(
        RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t()
    )
    try:
        assert push is not None
        state = _push_until_parked(push)
        client, ours = server.client_addr, server.lsock.getsockname()
        assert client is not None
        _steady_unsent(client, ours)
        push.cancel_handle().cancel()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        state["thread"].join(WAIT_S)
        assert not state["thread"].is_alive()
        # The send's exception holds the push through its traceback.
        state.clear()
        push = None
        gc.collect()
        _wait_row_gone(client, ours)
        assert server.read_to_the_end() == "a reset"
    finally:
        server.close()


_PARKED_PUSH_CHILD = """
import atexit, sys, threading, time

def close_after_the_exit_hook():
    worker.join(10)
    target.close()
    print("CLOSED", flush=True)

# Registered before tstrans is imported, so it runs after tstrans's own
# exit hook has fired every live cancel.
if sys.argv[2] == "close":
    atexit.register(close_after_the_exit_hook)

from tstrans.rtp import PushDescription, RtspClient, RtspClientConfig

bundle = (bytes([0x47, 0x1F, 0xFF, 0x10]) + b"\\xff" * 184) * 7
push = RtspClient.push(RtspClientConfig(sys.argv[1]), PushDescription.mp2t())
# With "sender" the sends and the close go through a Sender the push moved into.
target = push.into_sender() if sys.argv[3] == "sender" else push
send = target.send_bytes if sys.argv[3] == "sender" else push.send_ts
sent = [0]

def run():
    try:
        while True:
            send(bundle)
            sent[0] += 1
    except Exception:
        pass

worker = threading.Thread(target=run, daemon=True)
worker.start()
last, since = -1, time.monotonic()
while time.monotonic() - since < 0.3:
    if sent[0] != last:
        last, since = sent[0], time.monotonic()
    time.sleep(0.01)
print("PARKED", flush=True)
"""


def _exit_with_a_parked_push(
    server: ScriptedRecordServer, how: str, through: str = "session"
) -> str:
    """Run a child interpreter that parks a send to `server` and exits;
    `how` is "close" for a child whose own exit handler closes the session
    after tstrans's exit hook, "open" for one that leaves it open.
    `through` is "sender" for a child that moves the push into a `Sender`
    first and sends and closes through it."""
    pkg_parent = os.path.dirname(os.path.dirname(os.path.abspath(tstrans.__file__)))
    r = subprocess.run(
        [sys.executable, "-c", _PARKED_PUSH_CHILD, server.url, how, through],
        capture_output=True,
        text=True,
        timeout=30.0,
        env={**os.environ, "PYTHONPATH": pkg_parent},
    )
    assert "PARKED" in r.stdout, f"{r.stdout}\n{r.stderr}"
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"
    return r.stdout


def test_interpreter_exit_closes_a_parked_push_in_order() -> None:
    """A child interpreter that exits with a send parked and the session
    open: the session is never ended in the process, and the process's exit
    closes the connection in order, so the server reads what the kernel held
    and then a clean end."""
    server = ScriptedRecordServer(stop_reading=True)
    try:
        _exit_with_a_parked_push(server, "open")
        assert server.read_to_the_end() == "a clean end"
    finally:
        server.close()


def test_a_push_closed_after_the_exit_hook_closes_in_order() -> None:
    """The application's own exit handler closes the session after the exit
    hook fired its cancel: that cancel is not the caller's, so the close is
    in order although the kernel holds what the server did not read."""
    server = ScriptedRecordServer(stop_reading=True)
    try:
        out = _exit_with_a_parked_push(server, "close")
        assert "CLOSED" in out, out
        assert server.read_to_the_end() == "a clean end"
    finally:
        server.close()


def test_a_sender_closed_after_the_exit_hook_closes_its_push_in_order() -> None:
    """As above for a push moved into a `Sender`: the exit hook's cancel is
    not the caller's at the sender's close either."""
    server = ScriptedRecordServer(stop_reading=True)
    try:
        out = _exit_with_a_parked_push(server, "close", "sender")
        assert "CLOSED" in out, out
        assert server.read_to_the_end() == "a clean end"
    finally:
        server.close()


@pytest.mark.skipif(
    sys.platform in ("linux", "android"), reason="there the caller's cancel resets"
)
def test_cancel_then_close_ends_a_push_in_order_off_linux() -> None:
    """Without the kernel's unsent count (macOS, Windows) the caller's
    cancel and close() end the connection in order: the server reads what
    the kernel held and then a clean end."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        push.cancel_handle().cancel()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        push.close()
        assert server.read_to_the_end() == "a clean end"
    finally:
        server.close()
        push.close()


def _fill_the_kernel(
    push: RtspPushSession, server: ScriptedRecordServer
) -> tuple[tuple, tuple]:
    """Send 100 bundles to a server that stopped reading (they fit in the
    client's buffers without a send parking) and wait until the kernel
    holds bytes it has not sent. Returns the client's and the server's
    addresses."""
    for _ in range(100):
        push.send_ts(TS_BUNDLE)
    client, ours = server.client_addr, server.lsock.getsockname()
    assert client is not None
    _steady_unsent(client, ours)
    return client, ours


def _wait_fin_wait1(local: tuple, remote: tuple) -> None:
    """Wait until the client's socket is in FIN_WAIT1: closed in order with
    bytes unsent. A socket already gone (a reset) fails at once."""
    deadline = time.monotonic() + WAIT_S
    while (state := _tcp_row_state(local, remote)) != FIN_WAIT1:
        assert state is not None, "the client's socket is gone (a reset)"
        assert time.monotonic() < deadline, f"the client's socket stayed: {state:#04x}"
        time.sleep(0.005)


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
def test_undelivered_timeout_and_undelivered_bytes() -> None:
    """close() on a push whose server reads nothing returns before
    `undelivered_timeout_ms`; the connection is reset when it has passed,
    and the closed session's `stats()` says how many bytes were not acknowledged."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(
        RtspClientConfig(server.url, sndbuf=262144, undelivered_timeout_ms=2_000),
        PushDescription.mp2t(),
    )
    try:
        client, ours = _fill_the_kernel(push, server)
        push.close()
        _wait_fin_wait1(client, ours)
        assert push.stats().undelivered_bytes == 0, "counted before the timeout"
        assert wait_until(lambda: push.stats().undelivered_bytes > 0, WAIT_S)
        assert _tcp_row_state(client, ours) is None
        assert push.stats().undelivered_bytes > 50_000, push.stats()
        assert server.read_to_the_end() == "a reset"
    finally:
        server.close()
        push.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
def test_a_push_to_given_addresses_has_the_undelivered_timeout_too() -> None:
    """`connect_to` and `undelivered_timeout_ms` in one config: the URL's
    host resolves nowhere, and the reset comes before the default 10 s."""
    server = ScriptedRecordServer(stop_reading=True)
    config = RtspClientConfig(
        server.url.replace("127.0.0.1", "camera.invalid"),
        sndbuf=262144,
        connect_to=[ipaddress.ip_address("127.0.0.1")],
        undelivered_timeout_ms=1_000,
    )
    assert repr(config).endswith('connect_to=["127.0.0.1"], undelivered_timeout_ms=1000)')
    push = RtspClient.push(config, PushDescription.mp2t())
    try:
        _fill_the_kernel(push, server)
        push.close()
        assert wait_until(lambda: push.stats().undelivered_bytes > 0, WAIT_S)
        assert server.read_to_the_end() == "a reset"
    finally:
        server.close()
        push.close()


def _convert(push: RtspPushSession, into: str) -> Any:
    if into == "sender":
        return push.into_sender()
    return push.into_mux_sender(video_only_program())


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
@pytest.mark.parametrize("into", ["sender", "mux_sender"])
@pytest.mark.parametrize("end", ["close", "with", "collect"])
def test_a_handle_taken_before_the_conversion_resets_the_shells_end(into: str, end: str) -> None:
    """A cancel handle taken from the session before the conversion stays
    the caller's: fired, then the shell's close(), its `with` exit or its
    collection resets the connection whose kernel holds unsent bytes."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t())
    try:
        handle = push.cancel_handle()
        client, ours = _fill_the_kernel(push, server)
        shell: Any = _convert(push, into)
        handle.cancel()
        if end == "close":
            shell.close()
        elif end == "with":
            with shell:
                pass
        else:
            shell = None
            gc.collect()
        _wait_row_gone(client, ours)
        assert server.read_to_the_end() == "a reset"
    finally:
        server.close()
        push.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
@pytest.mark.parametrize("into", ["sender", "mux_sender"])
def test_the_shells_own_handle_resets_its_close(into: str) -> None:
    """The shell's own cancel handle fired, then its close(): a reset."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t())
    try:
        client, ours = _fill_the_kernel(push, server)
        shell = _convert(push, into)
        shell.cancel_handle().cancel()
        shell.close()
        _wait_row_gone(client, ours)
        assert server.read_to_the_end() == "a reset"
    finally:
        server.close()
        push.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
@pytest.mark.parametrize("into", ["sender", "mux_sender"])
def test_a_shell_closed_without_a_cancel_ends_its_push_in_order(into: str) -> None:
    """A session handle taken and never fired: the shell's close() ends the
    connection in order although the kernel holds unsent bytes."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t())
    try:
        _never_fired = push.cancel_handle()
        client, ours = _fill_the_kernel(push, server)
        shell = _convert(push, into)
        shell.close()
        _wait_fin_wait1(client, ours)
        assert server.read_to_the_end() == "a clean end"
    finally:
        server.close()
        push.close()


@pytest.mark.skipif(sys.platform != "linux", reason="reads /proc/self/net/tcp")
def test_a_session_handle_fired_after_the_shells_close_began_ends_in_order() -> None:
    """The session's handle fired once the shell's close() has woken the
    push, so after that close read whose cancel it was: the connection
    ends in order and the close returns once, without an error."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url, sndbuf=262144), PushDescription.mp2t())
    try:
        handle = push.cancel_handle()
        client, ours = _fill_the_kernel(push, server)
        sender = push.into_sender()
        own = sender.cancel_handle()
        closing = _Side(sender.close)
        assert wait_until(own.is_cancelled, WAIT_S), "the close never woke the push"
        handle.cancel()
        assert closing.outcome() is None
        _wait_fin_wait1(client, ours)
        assert server.read_to_the_end() == "a clean end"
    finally:
        server.close()
        push.close()


def test_close_during_a_parked_send_cancels_first() -> None:
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        handle = push.cancel_handle()
        state = _push_until_parked(push)
        closed = threading.Event()
        closer = threading.Thread(target=lambda: (push.close(), closed.set()), daemon=True)
        close_at = time.monotonic()
        closer.start()
        # The close fires the cancel before it waits for the send's lock, so
        # the send ends as a cancel, well inside the 5 s stall that would
        # end it as BROKEN.
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        assert state["returned_at"] - close_at < 1.0
        exc = state["exc"]
        assert isinstance(exc, RtpError), exc
        assert exc.kind is RtpErrorKind.CLOSED
        assert handle.is_cancelled()
        # The close then ends the session within its bounds (TEARDOWN 500 ms,
        # the client's thread 2 s).
        assert closed.wait(WAIT_S), "close() did not return"
    finally:
        server.close()
        push.close()


def test_is_session_alive_answers_at_once_while_a_send_is_parked() -> None:
    """A parked send holds the session: the probe counts it as live and
    does not wait for it. Once closed or converted it reads `False`."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        asked_at = time.monotonic()
        assert push.is_session_alive() is True
        # The parked send stays parked until the 5 s no-byte rule ends it;
        # an answer that waited for it would come only then.
        assert time.monotonic() - asked_at < 2.5
        push.close()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        assert push.is_session_alive() is False
    finally:
        server.close()
        push.close()
    server = ScriptedRecordServer()
    try:
        push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
        sender = push.into_sender()
        assert push.is_session_alive() is False
        sender.close()
    finally:
        server.close()


def test_stats_answers_at_once_while_a_send_is_parked() -> None:
    """`stats()` reads the push's counters without the session: a send
    parked on another thread does not hold it up."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        blocked, got = call_with_hang_deadline(push.stats, 2.5)
        still_parked = not state["ended"].is_set()
        end = push.end_reason()
        push.close()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        assert not blocked, "stats() waited behind the parked send"
        assert still_parked, "the send was not parked when stats() answered"
        s = got["value"]
        assert isinstance(s, RtspPushStats)
        assert s.packets_sent >= state["sent"]
        assert end is None
    finally:
        server.close()
        push.close()


def test_end_reason_after_a_server_close() -> None:
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        assert push.end_reason() is None
        assert push.end_detail() is None
        server.close()  # the server closes the connection
        assert wait_until(lambda: push.end_reason() is not None, WAIT_S), "no end recorded"
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN
        assert push.end_detail() is None
        assert push.is_session_alive() is False
    finally:
        push.close()
    assert push.end_reason() is EndReason.CLEAN_TEARDOWN


def test_stats_and_end_reason_after_close() -> None:
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        push = RtspClient.push(RtspClientConfig(_url(server, "/cam")), PushDescription.mp2t())
        for _ in range(10):
            push.send_ts(TS_BUNDLE)
        kept = push.stats()
        push.close()
        assert wait_until(lambda: mount.stats().rtp_packets_received == 10, WAIT_S), mount.stats()
        s = push.stats()
        assert s.packets_sent == 10
        assert s.bytes_sent == 10 * (12 + len(TS_BUNDLE))
        assert s.frames_dropped_at_close == 0
        assert kept.packets_sent == 10, "a record keeps its values"
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN
        # teardown() after close is still CLOSED; the reads are not.
        with pytest.raises(RtspError) as ei:
            push.teardown()
        assert ei.value.kind is RtspErrorKind.CLOSED
        assert repr(push.stats()) == repr(s)
        # The same after a teardown() that returned.
        mount = server.add_publish_mount("/cam2")
        push = RtspClient.push(RtspClientConfig(_url(server, "/cam2")), PushDescription.mp2t())
        for _ in range(5):
            push.send_ts(TS_BUNDLE)
        assert push.teardown() is None
        assert wait_until(lambda: mount.stats().rtp_packets_received == 5, WAIT_S), mount.stats()
        assert push.stats().packets_sent == 5
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN


def test_close_with_media_still_queued_counts_it_as_dropped_at_close() -> None:
    """The server stops reading, the client's queue fills behind a parked
    send, and `close()` drops what is queued: `frames_dropped_at_close`
    counts it; nothing came in, so `frames_dropped_inbound` stays 0."""
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        push.close()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        s = push.stats()
        assert s.frames_dropped_at_close > 0, s
        assert s.frames_dropped_inbound == 0, s
    finally:
        server.close()
        push.close()


def test_frames_the_server_sends_on_a_media_channel_count_as_dropped_inbound() -> None:
    """Two interleaved frames on the push's RTP channel (0) are read and
    dropped: `frames_dropped_inbound` counts them, `frames_dropped_at_close`
    stays 0 through a clean close."""

    def two_frames(conn: socket.socket) -> None:
        conn.sendall((b"$\x00" + (4).to_bytes(2, "big") + b"abcd") * 2)

    server = ScriptedRecordServer(after_record=two_frames)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        assert wait_until(lambda: push.stats().frames_dropped_inbound == 2, WAIT_S), push.stats()
        push.close()
        s = push.stats()
        assert s.frames_dropped_inbound == 2, s
        assert s.frames_dropped_at_close == 0, s
    finally:
        server.close()
        push.close()


def test_a_reset_by_the_server_ends_the_push_with_a_detail() -> None:
    """The server resets the connection after RECORD: the push records
    `TRANSPORT_FAILED`, and `end_detail()` names the failure."""

    def reset(conn: socket.socket) -> None:
        # Linger 0: the close sends a reset instead of a FIN.
        conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        conn.close()

    server = ScriptedRecordServer(after_record=reset)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        assert wait_until(lambda: push.end_reason() is not None, WAIT_S), "no end recorded"
        assert push.end_reason() is EndReason.TRANSPORT_FAILED
        detail = push.end_detail()
        assert isinstance(detail, str) and detail, detail
        assert push.is_session_alive() is False
    finally:
        server.close()
        push.close()
    assert push.end_reason() is EndReason.TRANSPORT_FAILED
    assert push.end_detail() == detail


def test_stats_and_end_reason_after_into_sender() -> None:
    """The session keeps the push's counters and end after a conversion:
    they follow the sender that now owns the push."""
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        sender = push.into_sender()
        assert push.stats().packets_sent == 0
        sender.send_bytes(TS_BUNDLE)
        assert wait_until(lambda: server.rtp_frames == 1, WAIT_S), server.rtp_frames
        assert push.stats().packets_sent == 1
        assert push.end_reason() is None
        sender.close()
        assert push.end_reason() is EndReason.CANCELLED
        assert push.stats().packets_sent == 1
    finally:
        server.close()
        push.close()


def test_stats_and_end_reason_after_into_mux_sender() -> None:
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        mux = push.into_mux_sender(video_only_program())
        for i in range(3):
            mux.send_video(_access_unit(i), pts=Pts90khz.from_raw(i * 3000), key_frame=(i == 0))
        assert wait_until(lambda: server.rtp_frames >= 1, WAIT_S), server.rtp_frames
        assert wait_until(lambda: push.stats().packets_sent == server.rtp_frames, WAIT_S)
        assert push.end_reason() is None
        mux.close()
        assert push.end_reason() is EndReason.CANCELLED
        assert push.stats().packets_sent >= 1
    finally:
        server.close()
        push.close()


def test_stats_racing_close_never_fails() -> None:
    server = ScriptedRecordServer()
    try:
        for _ in range(10):
            push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
            answers: list[object] = []
            errs: list[BaseException] = []
            stop = threading.Event()

            def read(push: RtspPushSession = push) -> None:
                while not stop.is_set():
                    try:
                        answers.append(push.stats())
                        push.end_reason()
                        push.end_detail()
                    except BaseException as exc:  # noqa: BLE001
                        errs.append(exc)
                        return

            t = threading.Thread(target=read, daemon=True)
            t.start()
            assert wait_until(lambda: len(answers) > 0, WAIT_S)
            push.close()
            n = len(answers)
            assert wait_until(lambda: len(answers) > n, WAIT_S)
            stop.set()
            t.join(WAIT_S)
            assert not t.is_alive()
            assert not errs, errs
            assert all(isinstance(a, RtspPushStats) for a in answers)
            server.close()
            server = ScriptedRecordServer()
    finally:
        server.close()


def test_a_poisoned_session_refuses_calls_but_closes() -> None:
    """A panic inside a call poisons the session: every call that needs
    the session raises `RtspError(CLOSED)` naming the poisoning, the reads
    kept outside it still answer, and `close()` still ends the push, as
    `teardown()` (a close that reports) does."""
    poison = rtp_hook("_push_poison_for_test")
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        push.send_ts(TS_BUNDLE)
        poison(push)
        for call in (
            lambda: push.send_ts(TS_BUNDLE),
            lambda: push.send_video(START + b"\x65\x00", pts=Pts90khz.from_raw(0)),
            lambda: push.send_klv(KLV_UNIT, pts=Pts90khz.from_raw(0)),
            push.pause,
            push.resume,
            push.cancel_handle,
            push.into_sender,
            lambda: push.into_mux_sender(video_only_program()),
        ):
            with pytest.raises(RtspError) as ei:
                call()
            assert ei.value.kind is RtspErrorKind.CLOSED
            assert "poisoned" in str(ei.value), ei.value
        assert push.is_session_alive() is False
        assert push.stats().packets_sent == 1
        push.close()
        assert wait_until(lambda: "TEARDOWN" in server.methods, WAIT_S), server.methods
        assert server.rtp_frames == 1
        with pytest.raises(RtpError) as rtp_ei:
            push.send_ts(TS_BUNDLE)
        assert rtp_ei.value.kind is RtpErrorKind.CLOSED
    finally:
        server.close()
        push.close()
    server = ScriptedRecordServer()
    try:
        push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
        poison(push)
        assert push.teardown() is None
        assert "TEARDOWN" in server.methods
    finally:
        server.close()
        push.close()


def test_finish_after_into_sender_delivers_every_packet() -> None:
    """`Sender.finish()` over a push cancels nothing: the partial bundle it
    holds and everything queued is written before the TEARDOWN, which
    `close()` (cancel first) would drop."""
    bundles = 20
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        sender = push.into_sender()
        for _ in range(bundles):
            sender.send_bytes(TS_BUNDLE)
        sender.send_bytes(TS_PACKET * 3)  # a partial bundle, held by the sender
        assert sender.finish() is None
        assert wait_until(lambda: "TEARDOWN" in server.methods, WAIT_S), server.methods
        assert server.rtp_frames == bundles + 1, server.rtp_frames
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN
        s = push.stats()
        assert s.packets_sent == bundles + 1
        assert s.frames_dropped_at_close == 0
        sender.close()
        assert server.methods.count("TEARDOWN") == 1
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN
    finally:
        server.close()
        push.close()


def test_finish_raises_the_drain_error_and_still_closes() -> None:
    """A push the server already ended cannot take the partial bundle:
    `finish()` raises the send's error, the sender is closed after, and a
    second `finish()` raises `CLOSED`."""
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        sender = push.into_sender()
        sender.send_bytes(TS_PACKET * 3)
        server.close()
        assert wait_until(lambda: push.end_reason() is not None, WAIT_S), "no end recorded"
        with pytest.raises(RtpError) as ei:
            sender.finish()
        assert ei.value.kind is RtpErrorKind.BROKEN
        assert sender.is_alive() is False
        with pytest.raises(RtpError) as ei:
            sender.finish()
        assert ei.value.kind is RtpErrorKind.CLOSED
        assert push.end_reason() is EndReason.CLEAN_TEARDOWN
    finally:
        server.close()
        push.close()


def test_a_push_honours_the_interval() -> None:
    """A push's keepalive pings follow `keepalive_interval_ms`: two within
    a few hundred ms of RECORD, where the default cadence would wait half
    the server's session timeout."""
    server = ScriptedRecordServer()
    cfg = RtspClientConfig(server.url, keepalive_interval_ms=200)
    push = RtspClient.push(cfg, PushDescription.mp2t())
    try:

        def pings() -> int:
            m = server.methods
            after = m[m.index("RECORD") + 1 :] if "RECORD" in m else []
            return sum(1 for x in after if x in ("OPTIONS", "GET_PARAMETER"))

        assert wait_until(lambda: pings() >= 2, limit=10.0), server.methods
    finally:
        push.close()
        server.close()


def test_a_conversion_while_a_send_is_parked_refuses_and_consumes_nothing() -> None:
    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    handle = push.cancel_handle()
    # Ends a conversion that waits for the parked send instead of refusing.
    # Started once the send is parked: it bounds the conversions, not the fill.
    watchdog = threading.Timer(3.0, handle.cancel)
    try:
        state = _push_until_parked(push)
        watchdog.start()
        for convert in (push.into_sender, lambda: push.into_mux_sender(video_only_program())):
            with pytest.raises(RuntimeError, match="in progress"):
                convert()
        assert not handle.is_cancelled(), "a conversion waited for the parked send"
        # Nothing was consumed: the session is still open and closes as usual.
        assert push.cancel_handle() is not None
        assert push.is_session_alive() is True
        push.close()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        exc = state["exc"]
        assert isinstance(exc, RtpError), exc
        assert exc.kind is RtpErrorKind.CLOSED
    finally:
        watchdog.cancel()
        server.close()
        push.close()


def test_a_conversion_behind_a_query_waits_for_it_and_converts() -> None:
    """Only a query holds the session: a conversion waits for it (it is
    not a call that may park) and converts once the query lets go."""
    hold = rtp_hook("_push_hold_as_reader_for_test")
    release = rtp_hook("_push_release_for_test")
    reader_holds = rtp_hook("_push_reader_holds_for_test")
    conversion_rounds = rtp_hook("_push_conversion_rounds_for_test")
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        holder = _Side(lambda: hold(push))
        try:
            assert wait_until(reader_holds, WAIT_S), "the probe never held the session"
            converting = _Side(push.into_sender)
            assert wait_until(lambda: conversion_rounds() >= 1, WAIT_S), "the conversion never met the hold"
            release()
            assert converting.outcome() is None, converting.exc
        finally:
            release()
        assert holder.outcome() is None, holder.exc
        sender = converting.returned
        assert isinstance(sender, Sender)
        assert push.is_session_alive() is False
        sender.send_bytes(TS_BUNDLE)
        assert wait_until(lambda: server.rtp_frames == 1, WAIT_S), server.rtp_frames
        sender.close()
    finally:
        release()
        server.close()
        push.close()


def test_close_during_a_pause_awaiting_its_reply_cancels_first() -> None:
    server = ScriptedRecordServer(answer_pause=False)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        push.send_ts(TS_BUNDLE)
        pausing = _Side(push.pause)
        # The PAUSE is on the wire and its reply never comes: the call
        # waits for its request timeout unless the close cancels it.
        assert wait_until(lambda: "PAUSE" in server.methods, WAIT_S), "the PAUSE was never written"
        close_at = time.monotonic()
        push.close()
        assert time.monotonic() - close_at < 4.0
        exc = pausing.outcome()
        assert isinstance(exc, RtspError), exc
        assert exc.kind is RtspErrorKind.CLOSED
    finally:
        server.close()
        push.close()


def test_a_teardown_behind_a_query_does_not_cancel_for_a_send_waiting_for_the_session() -> None:
    """A query holds the session, a send waits for it, then `teardown()`
    begins: neither holder can park on the network, so nothing is
    cancelled. The teardown waits out the query, writes the queue and
    returns; the waiting send gets the session after the close began, runs
    nothing and raises CLOSED."""
    hold = rtp_hook("_push_hold_as_reader_for_test")
    release = rtp_hook("_push_release_for_test")
    reader_holds = rtp_hook("_push_reader_holds_for_test")
    parking_waiters = rtp_hook("_push_parking_waiters_for_test")
    close_rounds = rtp_hook("_push_close_rounds_for_test")
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        for _ in range(3):
            push.send_ts(TS_BUNDLE)
        holder = _Side(lambda: hold(push))
        try:
            assert wait_until(reader_holds, WAIT_S), "the probe never held the session"
            # A call in flight counts as live, and the probe does not wait.
            assert push.is_session_alive() is True
            sender = _Side(lambda: push.send_ts(TS_BUNDLE))
            assert wait_until(lambda: parking_waiters() == 1, WAIT_S), "the send never waited"
            tearing = _Side(push.teardown)
            assert wait_until(lambda: close_rounds() >= 1, WAIT_S), "the teardown never met the hold"
            release()
            assert tearing.outcome() is None, tearing.exc
            exc = sender.outcome()
            assert isinstance(exc, RtpError), exc
            assert exc.kind is RtpErrorKind.CLOSED
        finally:
            release()
        assert holder.outcome() is None, holder.exc
        assert "TEARDOWN" in server.methods
        assert server.rtp_frames == 3, "the waiting send wrote a frame, or the queue was dropped"
    finally:
        release()
        server.close()
        push.close()


def test_push_description_constructors_take_bytes_like() -> None:
    au = _access_unit(0)
    for wrap in (memoryview, bytearray):
        assert isinstance(PushDescription.h264_from_key_frame(wrap(au)), PushDescription)
        assert isinstance(
            PushDescription.h265(wrap(b"\x40\x01\x0c"), wrap(b"\x42\x01\x01"), wrap(b"\x44\x01\xc0")),
            PushDescription,
        )
    h265_au = b"".join(
        START + n for n in (b"\x40\x01\x0c", b"\x42\x01\x01", b"\x44\x01\xc0", b"\x26\x01\x00")
    )
    assert isinstance(PushDescription.h265_from_key_frame(memoryview(h265_au)), PushDescription)
    # The parameter sets are read from the buffers, not only accepted: the
    # library's server takes the SPS and PPS.
    with _start_server() as server:
        mount = server.add_publish_mount("/cam")
        desc = PushDescription.h264([memoryview(SPS), bytearray(PPS)])
        with RtspClient.push(RtspClientConfig(_url(server, "/cam")), desc):
            info = mount.publisher()
            assert info is not None and info.shape is PublishShape.ELEMENTARY


def test_push_description_constructors_refuse_an_int_where_bytes_belong() -> None:
    # An int is not read as that many zero bytes: it is refused at the call.
    blob: Any = SPS + PPS
    with pytest.raises(TypeError):
        PushDescription.h264([SPS, 0])  # type: ignore[list-item]
    # A bytes object where the list goes is a sequence of ints.
    with pytest.raises(TypeError):
        PushDescription.h264(blob)
    with pytest.raises(TypeError):
        PushDescription.h265(3, SPS, PPS)  # type: ignore[arg-type]


def test_an_h264_description_without_parameter_sets_is_refused_by_push() -> None:
    server = ScriptedRecordServer()
    try:
        with pytest.raises(RtspError) as ei:
            RtspClient.push(RtspClientConfig(server.url), PushDescription.h264([]))
        assert ei.value.kind is RtspErrorKind.PROTOCOL
        # Refused before a request was written: the server's thread has read
        # the connection to its end, so a late request would be counted.
        server.thread.join(WAIT_S)
        assert not server.thread.is_alive(), "the client kept the connection"
        assert server.methods == []
    finally:
        server.close()


def test_interpreter_exit_cancels_an_open_session() -> None:
    """The exit hook (`_fire_cancel_sources_at_exit`, run by `atexit`)
    fires the cancel of a session left open. Run in a child interpreter:
    the hook marks the process as exiting."""
    script = textwrap.dedent(
        """
        from tstrans._native import _fire_cancel_sources_at_exit
        from tstrans.rtp import PushDescription, RtspClient, RtspClientConfig
        from tstrans.rtp import RtspServer, RtspServerConfig

        server = RtspServer.start(RtspServerConfig(bind_addr="127.0.0.1:0"))
        server.add_publish_mount("/cam")
        url = "rtsp://%s:%d/cam" % server.local_addr()
        push = RtspClient.push(RtspClientConfig(url), PushDescription.mp2t())
        handle = push.cancel_handle()
        print("BEFORE=%s" % handle.is_cancelled(), flush=True)
        _fire_cancel_sources_at_exit()
        print("AFTER=%s" % handle.is_cancelled(), flush=True)
        """
    )
    pkg_parent = os.path.dirname(os.path.dirname(os.path.abspath(tstrans.__file__)))
    r = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=30.0,
        env={**os.environ, "PYTHONPATH": pkg_parent},
    )
    assert "BEFORE=False" in r.stdout, f"{r.stdout}\n{r.stderr}"
    assert "AFTER=True" in r.stdout, f"{r.stdout}\n{r.stderr}"
    assert r.returncode == 0, f"exit={r.returncode}\n{r.stdout}\n{r.stderr}"


# ---------------------------------------------------------------------------
# close_outcome(): how the push's close ended
# ---------------------------------------------------------------------------


def _outcome(kind: Any, status: Optional[int] = None, detail: str = "") -> Any:
    from tstrans.rtp import PushCloseOutcome

    return PushCloseOutcome(kind=kind, status=status, detail=detail)


def test_close_outcome_is_none_while_open() -> None:
    from tstrans.rtp import PushCloseKind

    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        assert push.close_outcome() is None
        push.send_ts(TS_BUNDLE)
        assert push.close_outcome() is None
        push.close()
        assert push.close_outcome() == _outcome(PushCloseKind.CLEAN)
    finally:
        server.close()
        push.close()


def test_a_mux_sender_finish_then_the_session_reads_a_clean_close() -> None:
    from tstrans.rtp import PushCloseKind

    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        mux = push.into_mux_sender(video_only_program())
        for i in range(3):
            mux.send_video(_access_unit(i), pts=Pts90khz.from_raw(i * 3000), key_frame=(i == 0))
        assert push.close_outcome() is None
        assert mux.finish() is None
        assert push.close_outcome() == _outcome(PushCloseKind.CLEAN)
        assert "TEARDOWN" in server.methods
        # The first close's outcome is kept.
        mux.close()
        assert push.close_outcome() == _outcome(PushCloseKind.CLEAN)
    finally:
        server.close()
        push.close()


def test_a_refused_teardown_is_read_with_its_status() -> None:
    from tstrans.rtp import PushCloseKind

    refused = _outcome(PushCloseKind.TEARDOWN_REFUSED, 501, "X")
    # A sender shell's `finish()` cannot report the refusal; the session can.
    server = ScriptedRecordServer(teardown_status=501)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        sender = push.into_sender()
        sender.send_bytes(TS_BUNDLE)
        assert sender.finish() is None
        assert push.close_outcome() == refused
        sender.close()
    finally:
        server.close()
        push.close()
    # The session's own silent `close()` keeps it too.
    server = ScriptedRecordServer(teardown_status=501)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        push.send_ts(TS_BUNDLE)
        assert push.close() is None
        assert push.close_outcome() == refused
    finally:
        server.close()
        push.close()


def test_close_outcome_after_into_sender_and_finish() -> None:
    from tstrans.rtp import PushCloseKind

    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        sender = push.into_sender()
        assert push.close_outcome() is None
        sender.send_bytes(TS_BUNDLE)
        assert push.close_outcome() is None
        assert sender.finish() is None
        assert push.close_outcome() == _outcome(PushCloseKind.CLEAN)
        sender.close()
        push.close()
        assert push.close_outcome() == _outcome(PushCloseKind.CLEAN)
    finally:
        server.close()
        push.close()
    # A sender's `close()` cancels first: the push reads the cancel.
    server = ScriptedRecordServer()
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        sender = push.into_sender()
        sender.send_bytes(TS_BUNDLE)
        sender.close()
        assert push.close_outcome() == _outcome(PushCloseKind.CANCELLED)
    finally:
        server.close()
        push.close()


def test_close_outcome_never_waits_behind_a_parked_send() -> None:
    from tstrans.rtp import PushCloseKind

    from _builders.parked import slot_held

    server = ScriptedRecordServer(stop_reading=True)
    push = RtspClient.push(RtspClientConfig(server.url), PushDescription.mp2t())
    try:
        state = _push_until_parked(push)
        assert slot_held(push), "the send does not hold the session"
        blocked, got = call_with_hang_deadline(push.close_outcome, 2.5)
        still_parked = slot_held(push) and not state["ended"].is_set()
        push.close()
        assert state["ended"].wait(WAIT_S), "the parked send did not end"
        assert not blocked, "close_outcome() waited behind the parked send"
        assert still_parked, "the send was not parked when close_outcome() answered"
        assert "exc" not in got, got
        assert got["value"] is None
        # The close found a send holding the session and fired the cancel.
        assert push.close_outcome() == _outcome(PushCloseKind.CANCELLED)
    finally:
        server.close()
        push.close()


def test_push_close_kind_has_one_member_per_rust_case() -> None:
    """The member names are the Rust `PushCloseOutcome` variants in
    SCREAMING_SNAKE_CASE, in order, numbered from 0 as the JVM's
    `Kind.code()` is: a variant added in Rust needs a member here (and a
    case in the binding's conversion)."""
    import re
    from pathlib import Path

    from tstrans.rtp import PushCloseKind

    here = Path(__file__).resolve()
    roots = [p for p in here.parents if (p / "crates" / "tst-rtp").is_dir()]
    assert roots, "the workspace's crates/tst-rtp was not found above the test"
    src = (roots[0] / "crates/tst-rtp/src/rtsp/client/push/mod.rs").read_text()
    m = re.search(r"pub enum PushCloseOutcome \{(.*?)\n\}", src, re.S)
    assert m, "pub enum PushCloseOutcome not found"
    body = "\n".join(
        line for line in m.group(1).splitlines() if not line.strip().startswith("//")
    )
    variants = re.findall(r"^    ([A-Z][A-Za-z0-9]*)\b", body, re.M)
    assert variants, "no variant read"
    snake = [re.sub(r"(?<!^)(?=[A-Z])", "_", v).upper() for v in variants]
    assert [k.name for k in PushCloseKind] == snake
    assert [k.value for k in PushCloseKind] == list(range(len(snake)))
