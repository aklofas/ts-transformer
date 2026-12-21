"""Numbered TS packets: packet `k` carries `k` big-endian after its
header, so a lost or duplicated stretch shows at its place."""

from __future__ import annotations

BUNDLE = 1316


def numbered(bundles: int) -> bytes:
    """`bundles` bundles of `BUNDLE` bytes of TS packets, each packet
    carrying its number."""
    out = bytearray()
    for k in range(bundles * BUNDLE // 188):
        out += bytes([0x47, 0x1F, 0xFF, 0x10]) + k.to_bytes(4, "big") + bytes(180)
    return bytes(out)
