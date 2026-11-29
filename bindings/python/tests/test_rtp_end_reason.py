"""Tests for `end_reason()` / `end_detail()` + `EndReason` on
`tstrans.rtp.RecvTransport` / `DemuxReceiver` / `H264Receiver`.

Per the STANDING TEST RULE, these tests assert kinds/outcomes only — no
wall-clock duration asserts.

The deterministic scenario exercised here is `close()` -> `CANCELLED`:
every receiver class records `EndReason.CANCELLED` when explicitly
closed (`RtpRecvTransport::close` / `H264Receiver::close`, both mirrored
by `Drop`). A genuine `CLEAN_TEARDOWN` requires a TCP-interleaved RTSP
peer to close its connection in an orderly way from a background
thread — no existing pytest fixture produces that scenario cheaply and
deterministically (the one full RTSP server/client loopback fixture,
`test_full_pipeline_rtsp_server_to_rtsp_client` in
test_rtp_integration.py, itself tears the receiver down via `.close()`,
which is the CANCELLED path, not a peer-initiated clean teardown), so
`close()` -> `CANCELLED` is the pinned minimum this file covers.
"""

from __future__ import annotations

from tstrans import shells
import tstrans.rtp
from tstrans.shells import EndReason

from _builders.ports import free_udp_port as _free_udp_port


# --------------------------------------------------------------------------- #
# EndReason enum shape                                                  #
# --------------------------------------------------------------------------- #


def test_stream_end_reason_values_are_pinned() -> None:
    """Numeric values are pinned cross-surface (C/Python/JVM); C
    additionally has `NONE = 0` — Python uses `None` for that case."""
    assert EndReason.CLEAN_TEARDOWN == 1
    assert EndReason.SESSION_EXPIRED == 2
    assert EndReason.KEEPALIVE_FAILED == 3
    assert EndReason.TRANSPORT_FAILED == 4
    assert EndReason.PROTOCOL_ERROR == 5
    assert EndReason.CANCELLED == 6


def test_redirected_end_reason_maps() -> None:
    """A redirect is its own member, with the number C and the JVM give
    it (9: 7 and 8 are `END_OF_STREAM` and `RECONNECT_EXHAUSTED`)."""
    assert EndReason["REDIRECTED"] == 9
    assert EndReason(9) is EndReason.REDIRECTED
    assert [m for m in EndReason if m.value == 9] == [EndReason.REDIRECTED]


def test_stream_end_reason_is_int_enum() -> None:
    assert issubclass(EndReason, int)
    assert "EndReason" in shells.__all__


# --------------------------------------------------------------------------- #
# Receiver                                                                    #
# --------------------------------------------------------------------------- #


def test_receiver_end_reason_none_on_fresh_receiver() -> None:
    port = _free_udp_port()
    with tstrans.rtp.RecvTransport(f"rtp://127.0.0.1:{port}") as r:
        assert r.end_reason() is None
        assert r.end_detail() is None


def test_receiver_end_reason_cancelled_after_close() -> None:
    port = _free_udp_port()
    r = tstrans.rtp.RecvTransport(f"rtp://127.0.0.1:{port}")
    r.close()
    assert r.end_reason() == EndReason.CANCELLED
    assert r.end_detail() is None
    # Idempotent — reading again after a second close doesn't change it.
    r.close()
    assert r.end_reason() == EndReason.CANCELLED


# --------------------------------------------------------------------------- #
# DemuxReceiver                                                               #
# --------------------------------------------------------------------------- #


def test_demux_receiver_end_reason_none_on_fresh_receiver() -> None:
    port = _free_udp_port()
    with shells.DemuxReceiver.open(f"rtp://127.0.0.1:{port}") as rx:
        assert rx.end_reason() is None
        assert rx.end_detail() is None


def test_demux_receiver_end_reason_cancelled_after_close() -> None:
    port = _free_udp_port()
    rx = shells.DemuxReceiver.open(f"rtp://127.0.0.1:{port}")
    rx.close()
    assert rx.end_reason() == EndReason.CANCELLED
    assert rx.end_detail() is None


# --------------------------------------------------------------------------- #
# H264Receiver                                                                #
# --------------------------------------------------------------------------- #


def test_h264_receiver_end_reason_none_on_fresh_receiver() -> None:
    with tstrans.rtp.H264Receiver.listen("rtp://127.0.0.1:0?pt=96") as rx:
        assert rx.end_reason() is None
        assert rx.end_detail() is None


def test_h264_receiver_end_reason_cancelled_after_close() -> None:
    rx = tstrans.rtp.H264Receiver.listen("rtp://127.0.0.1:0?pt=96")
    rx.close()
    assert rx.end_reason() == EndReason.CANCELLED
    assert rx.end_detail() is None
    # Idempotent — the snapshot survives a second close() call.
    rx.close()
    assert rx.end_reason() == EndReason.CANCELLED
