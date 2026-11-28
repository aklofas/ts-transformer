"""An `rtp://` receiving shell takes the packets of one SSRC at a time
(RFC 3550 §3 tells sources apart by SSRC) and counts the others in
`RtpStats.ssrc_rejected`."""

from __future__ import annotations

import socket
import struct

import pytest

import tstrans.rtp
from tstrans import shells

from _builders.ports import free_udp_port
from _builders.wait import wait_until
from test_rtp_demux_receiver import _park

_WAIT_S = 10.0


def _datagram(ssrc: int, seq: int) -> bytes:
    """One RTP datagram (RFC 3550 §5.1: V=2, PT 33) of SSRC `ssrc` carrying
    one TS packet."""
    return struct.pack("!BBHII", 0x80, 33, seq, seq * 3000, ssrc) + b"\x47" + b"\xff" * 187


@pytest.mark.parametrize("cls", [shells.DemuxReceiver, shells.Receiver])
def test_a_second_sender_into_an_rtp_receiver_is_dropped_and_counted(cls) -> None:
    """Sender A is taken first; sender B's two packets are dropped and
    counted, the count reads while a receive is parked and after close, and
    the record's repr names the field."""
    port = free_udp_port()
    rx = cls.open(f"rtp://127.0.0.1:{port}")
    try:
        t, _ = _park(rx)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as a, socket.socket(
            socket.AF_INET, socket.SOCK_DGRAM
        ) as b:
            a.sendto(_datagram(0xA, 1), ("127.0.0.1", port))
            b.sendto(_datagram(0xB, 1), ("127.0.0.1", port))
            b.sendto(_datagram(0xB, 2), ("127.0.0.1", port))
        assert wait_until(lambda: rx.rtp_stats().ssrc_rejected == 2, _WAIT_S), rx.rtp_stats()
        stats = rx.rtp_stats()
        assert isinstance(stats, tstrans.rtp.RtpStats)
        assert stats.malformed_packets == 0
        assert stats.source_rejected == 0
        assert "ssrc_rejected=2" in repr(stats), repr(stats)
    finally:
        rx.close()
    t.join(_WAIT_S)
    assert not t.is_alive()
    assert rx.rtp_stats().ssrc_rejected == 2
