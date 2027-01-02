"""Tests for `tstrans.hls`.

Covers:
- Publisher ABC: cannot instantiate; subclass-method enforcement.
- HlsPublisher: build (bind 127.0.0.1:0, TemporaryDirectory output_dir),
  push_ts, cut_segment, finish → assert .ts + .m3u8 on disk.
- MuxPublisher: with_config_hls → push_video / push_klv →
  finish_into_publisher → finish; KLV preserved in the .ts segment.
- HlsMode enum + HlsStats / PublisherStats / MuxPublisherStats dataclasses.
- Error cases: unaligned push, ops-after-finish, bad bind, bad URL.
- Error mapping wiring: every HlsErrorKind round-trips through Rust.

All filesystem output uses tempfile.TemporaryDirectory (never /tmp).
"""

from __future__ import annotations

import glob
import os
import re
import subprocess
import sys
import tempfile
import urllib.error
import urllib.request
from collections.abc import Callable

import pytest

# The `hls` cargo feature is default-on and ships in published wheels. This
# skip only fires for a `--no-default-features` source build; a missing
# `tstrans.hls` in a default build means an under-built wheel — investigate.
pytest.importorskip(
    "tstrans.hls",
    reason="tstrans.hls missing = under-built wheel (or --no-default-features build); investigate.",
    exc_type=ImportError,
)

import tstrans
import tstrans.hls
from tstrans.exceptions import HlsError, HlsErrorKind, MuxError, MuxErrorKind
from tstrans.hls import (
    HlsMode,
    HlsPublisher,
    HlsPublisherBuilder,
    HlsServerHandle,
    HlsStats,
    MuxPublisher,
    MuxPublisherStats,
    Publisher,
    PublisherStats,
)
from tstrans.codec import MispTimestamp, extract_misp_timestamp
from tstrans.mpegts import (
    Demuxer,
    DemuxerConfig,
    DemuxEvent,
    MuxerProgramConfigBuilder,
    Pts90khz,
    VideoCodec,
)

from _builders.mux_programs import masquerade_program as _masquerade_program
from _builders.mux_programs import video_data_program as _video_data_program
from _builders.mux_programs import video_klv_program as _video_klv_program
from _builders.native_hooks import native_hook

# 376 bytes = 2 × 188-byte TS packets (aligned).
TS_TWO_PACKETS = b"\x47" + b"\x00" * 187 + b"\x47" + b"\x00" * 187
# Minimal Annex-B IDR NAL (start code + nal_unit_type=5 + a byte).
NAL_IDR = b"\x00\x00\x00\x01\x65\xBB"
# A 24-byte KLV LS: ST 0601 UL (16 bytes) + a tiny body. We assert these
# raw bytes survive into the .ts PES payload (after the 5-byte AU-cell wrap
# the muxer prepends, the UL itself is unchanged).
KLV_ST0601 = (
    b"\x06\x0e\x2b\x34\x02\x0b\x01\x01"
    b"\x0e\x01\x03\x01\x01\x00\x00\x00"
    b"\x06\x01\x00\x02\x00\x00\x00\x01"
)


def _video_program(pid_video: int = 0x101) -> object:
    return (
        MuxerProgramConfigBuilder(1, 0x100)
        .add_video(pid_video, VideoCodec.H264)
        .build()
    )


# --------------------------------------------------------------------------- #
# Module surface                                                              #
# --------------------------------------------------------------------------- #


def test_module_re_exports() -> None:
    for name in (
        "Publisher",
        "PublisherStats",
        "HlsPublisher",
        "HlsPublisherBuilder",
        "MuxPublisher",
        "MuxPublisherStats",
        "HlsMode",
        "HlsStats",
        "HlsError",
        "HlsErrorKind",
    ):
        assert name in tstrans.hls.__all__
        assert getattr(tstrans.hls, name) is not None


# --------------------------------------------------------------------------- #
# Publisher ABC                                                               #
# --------------------------------------------------------------------------- #


def test_publisher_abc_cannot_instantiate() -> None:
    with pytest.raises(TypeError):
        Publisher()


def test_publisher_subclass_missing_methods_rejected() -> None:
    class Incomplete(Publisher):
        # Missing cut_segment / finish / stats — abc enforces all four.
        def push_ts(self, b: object) -> None:  # noqa: ANN001
            pass

    with pytest.raises(TypeError):
        Incomplete()


def test_publisher_complete_subclass_instantiates() -> None:
    class Complete(Publisher):
        def push_ts(self, b: object) -> None:  # noqa: ANN001
            pass

        def cut_segment(self) -> None:
            pass

        def finish(self) -> None:
            pass

        def stats(self) -> object:
            return PublisherStats(0, 0, None, None)

    inst = Complete()
    inst.push_ts(b"")
    assert isinstance(inst.stats(), PublisherStats)


def test_hls_publisher_is_virtual_subclass_of_publisher() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = (
            HlsPublisher.builder()
            .bind("127.0.0.1:0")
            .output_dir(d)
            .build()
        )
        try:
            assert isinstance(pub, Publisher)
        finally:
            pub.finish()


# --------------------------------------------------------------------------- #
# HlsMode + stats dataclasses                                                 #
# --------------------------------------------------------------------------- #


def test_hls_mode_enum() -> None:
    assert HlsMode.LIVE != HlsMode.EVENT
    assert HlsMode.LIVE != HlsMode.VOD
    assert HlsMode.EVENT != HlsMode.VOD


def test_publisher_stats_fields() -> None:
    s = PublisherStats(3, 1234, 500, 1_000_000)
    assert s.segments_written == 3
    assert s.bytes_written == 1234
    assert s.current_segment_age_us == 500
    assert s.last_segment_duration_us == 1_000_000
    # Optional duration fields default to None.
    s2 = PublisherStats(0, 0)
    assert s2.current_segment_age_us is None
    assert s2.last_segment_duration_us is None


def test_hls_stats_fields() -> None:
    s = HlsStats(2, 752, 0, 0, 1)
    assert s.segments_written == 2
    assert s.bytes_pushed_total == 752
    assert s.open_segment_bytes == 0
    assert s.forced_cuts == 0
    assert s.held_durations == 1


# --------------------------------------------------------------------------- #
# HlsPublisher direct push                                                    #
# --------------------------------------------------------------------------- #


def test_hls_publisher_push_cut_finish_writes_files() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = (
            HlsPublisher.builder()
            .bind("127.0.0.1:0")
            .output_dir(d)
            .segment_duration_ms(1000)
            .playlist_window(3)
            .mode(HlsMode.LIVE)
            .build()
        )
        # local_addr / local_port should reflect the OS-assigned port.
        addr = pub.local_addr()
        assert addr is not None and addr[0] == "127.0.0.1"
        assert pub.local_port() > 0

        pub.push_ts(TS_TWO_PACKETS)
        pub.cut_segment()
        pub.push_ts(TS_TWO_PACKETS)
        pub.cut_segment()

        stats = pub.stats()
        assert isinstance(stats, PublisherStats)
        assert stats.segments_written == 2
        assert stats.bytes_written == 2 * len(TS_TWO_PACKETS)

        hstats = pub.hls_stats()
        assert isinstance(hstats, HlsStats)
        assert hstats.segments_written == 2

        playlist = pub.render_playlist(False)
        assert "#EXTM3U" in playlist

        pub.finish()

        # finish writes playlist.m3u8 + the .ts segments to disk.
        assert os.path.exists(os.path.join(d, "playlist.m3u8"))
        segs = sorted(glob.glob(os.path.join(d, "*.ts")))
        assert segs, "no .ts segments written"


def test_hls_publisher_ops_after_finish_raise_finished() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        pub.finish()
        with pytest.raises(HlsError) as ei:
            pub.push_ts(TS_TWO_PACKETS)
        assert ei.value.kind == HlsErrorKind.FINISHED
        # close() is idempotent — no raise even after finish.
        pub.close()


def test_hls_publisher_unaligned_push_rejected() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        try:
            with pytest.raises(HlsError) as ei:
                pub.push_ts(b"\x47" * 187)  # not a multiple of 188
            assert ei.value.kind == HlsErrorKind.UNALIGNED_PUSH_TS
        finally:
            pub.finish()


def test_hls_builder_bad_bind_raises_value_error() -> None:
    with pytest.raises(ValueError):
        HlsPublisher.builder().bind("not-an-addr").build()


def test_hls_builder_from_url_bad_scheme_raises_hls_error_url() -> None:
    with pytest.raises(HlsError) as ei:
        HlsPublisher.builder().from_url("rtsp://example.com:8000")
    assert ei.value.kind == HlsErrorKind.URL


def test_an_untouched_builder_builds_with_the_defaults(
    tmp_path: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A builder no setter was called on builds the default publisher: it
    serves on 127.0.0.1:8080, or reports that the port is taken."""
    # The default output directory is under the system's temporary directory.
    for var in ("TMPDIR", "TMP", "TEMP"):
        monkeypatch.setenv(var, str(tmp_path))
    try:
        pub = HlsPublisher.builder().build()
    except HlsError as e:
        assert e.kind == HlsErrorKind.BIND_FAILED, e
        return
    try:
        assert pub.local_addr() == ("127.0.0.1", 8080)
    finally:
        pub.close()


def test_a_builder_builds_a_second_publisher_with_the_same_settings(tmp_path: object) -> None:
    builder = (
        HlsPublisher.builder()
        .no_server()
        .output_dir(str(tmp_path))
        .mode(HlsMode.EVENT)
        .http_limits(max_connections=7)
    )
    builder.build().finish()
    assert builder.http_limits_in_effect().max_connections == 7

    second = builder.build()
    assert second.local_addr() is None, "no_server() was kept"
    second.push_ts(TS_TWO_PACKETS)
    second.cut_segment()
    second.finish()
    with open(os.path.join(str(tmp_path), "playlist.m3u8")) as f:
        assert "#EXT-X-ENDLIST" in f.read(), "the output directory and the mode were kept"


def test_a_second_build_whose_bind_is_refused_deletes_nothing(tmp_path: object) -> None:
    """The first publisher holds the address: the second build raises, and
    the files of the first are as they were."""
    out = str(tmp_path)
    builder = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(out).mode(HlsMode.EVENT)
    first = builder.build()
    try:
        first.push_ts(TS_TWO_PACKETS)
        first.cut_segment()
        addr = first.local_addr()
        assert addr is not None
        builder.bind(f"{addr[0]}:{addr[1]}")

        def files() -> dict[str, bytes]:
            found = {}
            for name in os.listdir(out):
                with open(os.path.join(out, name), "rb") as f:
                    found[name] = f.read()
            return found

        before = files()
        assert sorted(before) == ["playlist.m3u8", "segment_00000.ts"]
        with pytest.raises(HlsError) as ei:
            builder.build()
        assert ei.value.kind == HlsErrorKind.BIND_FAILED
        assert files() == before
    finally:
        first.close()


@pytest.mark.parametrize("new_builder", [HlsPublisher.builder, HlsPublisherBuilder])
def test_a_new_builder_takes_nothing_from_a_builder_that_built(
    tmp_path: object, new_builder: Callable[[], HlsPublisherBuilder]
) -> None:
    """Settings belong to the builder they were set on: a builder made
    after another one has built starts from the defaults, whichever way it
    is made."""
    first_out = os.path.join(str(tmp_path), "first")
    out = os.path.join(str(tmp_path), "second")
    os.makedirs(first_out)
    os.makedirs(out)
    (
        HlsPublisher.builder()
        .no_server()
        .output_dir(first_out)
        .basic_auth("alice", "s3cret")
        .http_limits(max_connections=7)
        .build()
        .finish()
    )

    builder = new_builder()
    assert builder.http_limits_in_effect().max_connections == 256
    pub = builder.bind("127.0.0.1:0").output_dir(out).build()
    try:
        assert pub.local_addr() is not None, "the new builder builds no server"
        pub.push_ts(TS_TWO_PACKETS)
        pub.cut_segment()
        try:
            with urllib.request.urlopen(  # noqa: S310
                f"http://127.0.0.1:{pub.local_port()}/playlist.m3u8", timeout=10
            ) as reply:
                status = reply.status
        except urllib.error.HTTPError as e:
            status = e.code
        assert status == 200, "the new builder asks for credentials"
    finally:
        pub.close()
    assert not glob.glob(os.path.join(first_out, "*.ts")), "written to the other builder's directory"


def test_a_setter_after_a_refused_build_keeps_the_earlier_settings(
    tmp_path: object, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The retry of a refused build serves with the credentials and the
    output directory set before it."""
    out = os.path.join(str(tmp_path), "out")
    os.makedirs(out)
    # Where a builder that lost its settings would write.
    for var in ("TMPDIR", "TMP", "TEMP"):
        monkeypatch.setenv(var, str(tmp_path))
    builder = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(out)
        .basic_auth("alice", "s3cret")
        .segment_duration_ms(100)
    )
    with pytest.raises(HlsError) as ei:
        builder.build()
    assert ei.value.kind == HlsErrorKind.INVALID_CONFIG

    pub = builder.segment_duration_ms(1000).build()
    try:
        pub.push_ts(TS_TWO_PACKETS)
        pub.cut_segment()
        assert glob.glob(os.path.join(out, "*.ts")), "the output directory was lost"
        with pytest.raises(urllib.error.HTTPError) as refused:
            urllib.request.urlopen(  # noqa: S310
                f"http://127.0.0.1:{pub.local_port()}/playlist.m3u8", timeout=10
            )
        assert refused.value.code == 401, "the credentials were lost"
    finally:
        pub.close()


# --------------------------------------------------------------------------- #
# MuxPublisher                                                                #
# --------------------------------------------------------------------------- #


def test_mux_publisher_video_then_finish_into_publisher() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        program = _video_program()
        mp = MuxPublisher.with_config_hls(pub, program)

        # The source HlsPublisher handle is now consumed.
        with pytest.raises(HlsError) as ei:
            pub.push_ts(TS_TWO_PACKETS)
        assert ei.value.kind == HlsErrorKind.FINISHED

        # Keyframes 4 s apart: each reaches the default 4 s segment_duration.
        for i in range(3):
            mp.push_video(NAL_IDR, pts=Pts90khz.from_raw(i * 360_000), key_frame=True)

        mstats = mp.stats()
        assert isinstance(mstats, MuxPublisherStats)
        assert mstats.bytes_pushed > 0
        # Keyframes *begin* segments (push_video cuts BEFORE pushing a
        # keyframe): the stream-head keyframe opens segment 0 without a
        # spurious zero-duration cut, and the 2nd + 3rd keyframes each cut.
        # So 3 keyframes → 2 cuts (segment 2 stays open until finish).
        assert mstats.cut_calls >= 2

        pstats = mp.publisher_stats()
        assert isinstance(pstats, PublisherStats)

        recovered = mp.finish_into_publisher()
        assert isinstance(recovered, HlsPublisher)
        recovered.finish()

        assert os.path.exists(os.path.join(d, "playlist.m3u8"))
        segs = sorted(glob.glob(os.path.join(d, "*.ts")))
        assert segs

        # Shell is consumed — a second finish raises CLOSED
        # (`MuxPublisherError::Closed`; was FINISHED before 0.7.0).
        with pytest.raises(HlsError) as ei2:
            mp.finish_into_publisher()
        assert ei2.value.kind == HlsErrorKind.CLOSED


def test_with_config_hls_rejected_config_leaves_the_publisher_usable() -> None:
    """A program config the muxer refuses raises before the publisher is
    taken, so the publisher still accepts pushes and a corrected retry
    wraps it."""
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        with pytest.raises(HlsError) as ei:
            MuxPublisher.with_config_hls(pub, _masquerade_program())
        assert ei.value.kind == HlsErrorKind.INVALID_CONFIG
        pub.push_ts(TS_TWO_PACKETS)  # not FINISHED
        mp = MuxPublisher.with_config_hls(pub, _video_program())
        mp.finish_into_publisher().finish()


def test_with_config_hls_racing_push_ts_never_panics() -> None:
    """`with_config_hls` must take ownership of the `HlsPublisher` handle
    through the publisher's own mutex (a shared `borrow()` + `take(py)`),
    never a PyO3 `borrow_mut()`. PyO3's own borrow check marks that handle
    borrowed for the whole duration of ANY `&self` method call on it,
    including `push_ts`'s native work inside `py.allow_threads` — so a
    `borrow_mut()` landing on another thread while a `push_ts` call is in
    flight panics ("Already borrowed" -> PanicException) instead of
    raising a Python exception. The outcome is success (this call
    won the take) or HlsError(FINISHED) — never a panic, on either
    thread.

    Characterisation test: the race is probabilistic, so the pusher thread
    is given a moment to get into its tight push loop (mirroring the
    `started.wait()` pattern in test_hls_cross_thread.py's `hammer()`)
    before the single `with_config_hls` attempt; a mutation that restores
    `borrow_mut()` fails this reliably.

    `pyo3_runtime.PanicException` derives from `BaseException`, not
    `Exception` — the pusher must catch `BaseException` or a panic would
    pass straight through unrecorded. Every recorded exception on either
    thread must be exactly `HlsError` (not just "not a panic"), so an
    unexpected `RuntimeError` (e.g. a poisoned-mutex path) fails the test
    too instead of being silently absorbed.
    """
    import threading

    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        program = _video_program()
        started = threading.Event()
        stop = threading.Event()
        errors: list[str] = []

        def pusher() -> None:
            while not stop.is_set():
                try:
                    pub.push_ts(TS_TWO_PACKETS)
                    started.set()
                except BaseException as exc:  # FINISHED once the take wins is expected
                    errors.append(type(exc).__name__)
                    started.set()

        t = threading.Thread(target=pusher, daemon=True)
        t.start()
        try:
            assert started.wait(10.0), "the pusher never completed a push"
            try:
                MuxPublisher.with_config_hls(pub, program)
            except HlsError as e:
                assert e.kind == HlsErrorKind.FINISHED
        finally:
            stop.set()
            t.join(5)
        assert not t.is_alive(), "the pusher thread did not stop"
        assert all(n == "HlsError" for n in errors), errors


def test_mux_publisher_klv_preserved_in_ts_segment() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        program = _video_klv_program()
        mp = MuxPublisher.with_config_hls(pub, program)

        mp.push_klv(KLV_ST0601, pts=Pts90khz.from_raw(0))
        mp.push_video(NAL_IDR, pts=Pts90khz.from_raw(90_000), key_frame=True)
        mp.cut_segment()
        recovered = mp.finish_into_publisher()
        recovered.finish()

        segs = sorted(glob.glob(os.path.join(d, "*.ts")))
        assert segs, "no segments produced"
        with open(segs[0], "rb") as f:
            seg_bytes = f.read()
        # Raw KLV UL passes through into the PES payload unchanged (the
        # 5-byte AU-cell header is prepended *before* the LS bytes, so the
        # KLV bytes appear verbatim as a substring).
        assert KLV_ST0601 in seg_bytes, "KLV bytes not found in segment"


def test_mux_publisher_push_video_with_dts_writes_both_timestamps() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        mp = MuxPublisher.with_config_hls(pub, _video_program())
        mp.push_video_with_dts(
            NAL_IDR, pts=Pts90khz.from_raw(18_000), dts=Pts90khz.from_raw(0), key_frame=True
        )
        mp.cut_segment()
        mp.finish_into_publisher().finish()

        segs = sorted(glob.glob(os.path.join(d, "*.ts")))
        assert segs, "no segments produced"
        with open(segs[0], "rb") as f:
            seg_bytes = f.read()
        pes = seg_bytes.find(b"\x00\x00\x01\xe0")
        assert pes >= 0, "video PES start"
        assert seg_bytes[pes + 7] == 0xC0, "PES flags: PTS and DTS present"
        assert seg_bytes[pes + 8] == 10, "PES header data length"


def test_mux_publisher_push_video_with_dts_needs_one_video_stream() -> None:
    with tempfile.TemporaryDirectory() as d:
        pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(d).build()
        two = (
            MuxerProgramConfigBuilder(1, 0x100)
            .add_video(0x101, VideoCodec.H264)
            .add_video(0x102, VideoCodec.H264)
            .build()
        )
        mp = MuxPublisher.with_config_hls(pub, two)
        with pytest.raises(Exception) as ei:
            mp.push_video_with_dts(
                NAL_IDR, pts=Pts90khz.from_raw(3_000), dts=Pts90khz.from_raw(0)
            )
        assert type(ei.value).__name__ == "MuxError", type(ei.value)


# --------------------------------------------------------------------------- #
# Error-mapping wiring                                                        #
# --------------------------------------------------------------------------- #


def test_hls_error_kind_count() -> None:
    assert len(HlsErrorKind) == 10


@pytest.mark.parametrize(
    "kind_name",
    [
        "URL",
        "IO",
        "BIND_FAILED",
        "INVALID_CONFIG",
        "UNALIGNED_PUSH_TS",
        "FINISHED",
        "TLS_DISABLED",
        "TLS",
        "INTERNAL",
        "CLOSED",
    ],
)
def test_hls_error_round_trips_from_rust(kind_name: str) -> None:
    """Every HlsErrorKind variant maps through the one raise path in Rust."""
    with pytest.raises(HlsError) as ei:
        native_hook("_raise_hls_error_for_test")(kind_name, f"test {kind_name}")
    assert ei.value.kind == getattr(HlsErrorKind, kind_name)
    assert kind_name in ei.value.message


# --------------------------------------------------------------------------- #
# Media-derived EXTINF                                                        #
# --------------------------------------------------------------------------- #


def test_extinf_is_media_derived() -> None:
    """MuxPublisher derives #EXTINF from PTS span, not wall-clock time."""
    with tempfile.TemporaryDirectory() as d:
        pub = (
            HlsPublisher.builder()
            .bind("127.0.0.1:0")
            .output_dir(d)
            .segment_duration_ms(1000)
            .playlist_window(3)
            .mode(HlsMode.EVENT)
            .build()
        )
        program = _video_program()
        mp = MuxPublisher.with_config_hls(pub, program)

        # Keyframes *begin* segments (push_video cuts BEFORE a keyframe):
        # PTS 0: stream-head keyframe — opens segment 0 (no spurious cut),
        #   baselining its start PTS at 0.
        mp.push_video(NAL_IDR, pts=Pts90khz.from_raw(0), key_frame=True)
        # PTS 45000: non-keyframe — appended to segment 0.
        mp.push_video(NAL_IDR, pts=Pts90khz.from_raw(45000), key_frame=False)
        # PTS 108000: keyframe past the 1.0 s target — cuts segment 0 (span
        #   0..108000 = 1.2 s at 90 kHz), then opens segment 1. The feed takes
        #   milliseconds, so 1.200 s can only be the media-derived EXTINF.
        mp.push_video(NAL_IDR, pts=Pts90khz.from_raw(108000), key_frame=True)

        hls = mp.finish_into_publisher()
        pl = hls.render_playlist(False)
        hls.finish()

        assert "#EXTINF:1.200," in pl, pl


def test_hls_publisher_cut_with_duration() -> None:
    """HlsPublisher.cut_segment_with_duration records the given µs as #EXTINF,
    held to the target when it would round above it."""
    with tempfile.TemporaryDirectory() as d:
        pub = (
            HlsPublisher.builder()
            .bind("127.0.0.1:0")
            .output_dir(d)
            .segment_duration_ms(1000)
            .playlist_window(3)
            .mode(HlsMode.EVENT)
            .build()
        )
        import tstrans.hls as _hls_mod

        assert isinstance(pub, _hls_mod.Publisher)
        pub.push_ts(TS_TWO_PACKETS)
        pub.cut_segment_with_duration(1_200_000)  # rounds to the 1 s target
        pub.push_ts(TS_TWO_PACKETS)
        pub.cut_segment_with_duration(3_200_000)  # does not
        pl = pub.render_playlist(False)
        held = pub.hls_stats().held_durations
        pub.finish()

        assert re.findall(r"#EXTINF:(.*),", pl) == ["1.200", "1.000"], pl
        assert held == 1


# --------------------------------------------------------------------------- #
# finish_serving + HlsServerHandle                                            #
# --------------------------------------------------------------------------- #


def test_finish_serving_serves_vod(tmp_path: object) -> None:
    """finish_serving keeps the HTTP server up; the terminal VOD playlist is
    fetchable and carries #EXT-X-ENDLIST."""
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .mode(HlsMode.VOD)
        .build()
    )
    pub.push_ts(b"\x47" + b"\x00" * 187)
    pub.cut_segment()
    with pub.finish_serving() as handle:
        assert isinstance(handle, HlsServerHandle)
        port = handle.local_port()
        assert port > 0
        assert handle.local_addr() == ("127.0.0.1", port)
        url = f"http://127.0.0.1:{port}/playlist.m3u8"
        with urllib.request.urlopen(url) as resp:  # noqa: S310
            body = resp.read().decode()
        assert "#EXT-X-ENDLIST" in body, body


def test_no_server_builds_twice_on_one_bind_and_finishes_to_files(tmp_path: object) -> None:
    """no_server skips the HTTP bind: two publishers share 127.0.0.1:8080,
    local_addr is None, finish() still writes the terminal playlist."""
    dir_a = os.path.join(str(tmp_path), "a")
    dir_b = os.path.join(str(tmp_path), "b")
    os.makedirs(dir_a)
    os.makedirs(dir_b)

    def build(d: str) -> HlsPublisher:
        return (
            HlsPublisher.builder()
            .bind("127.0.0.1:8080")
            .no_server()
            .output_dir(d)
            .mode(HlsMode.EVENT)
            .build()
        )

    a = build(dir_a)
    b = build(dir_b)
    assert a.local_addr() is None
    assert b.local_addr() is None
    assert a.local_port() is None
    a.push_ts(TS_TWO_PACKETS)
    a.cut_segment()
    a.finish()
    b.finish()
    with open(os.path.join(dir_a, "playlist.m3u8")) as f:
        assert "#EXT-X-ENDLIST" in f.read()


def test_segment_duration_floor(tmp_path: object) -> None:
    """500 ms is the shortest segment duration; below it the build is refused.

    EVENT mode: a LIVE window refuses 499 ms too.
    """

    def build(ms: int) -> HlsPublisher:
        b = HlsPublisher.builder().no_server().output_dir(str(tmp_path))
        return b.segment_duration_ms(ms).mode(HlsMode.EVENT).build()

    with pytest.raises(HlsError) as ei:
        build(499)
    assert ei.value.kind == HlsErrorKind.INVALID_CONFIG
    build(500).finish()


def test_finish_serving_is_refused_without_a_server(tmp_path: object) -> None:
    pub = (
        HlsPublisher.builder()
        .no_server()
        .output_dir(str(tmp_path))
        .mode(HlsMode.EVENT)
        .build()
    )
    pub.push_ts(TS_TWO_PACKETS)
    pub.cut_segment()
    with pytest.raises(HlsError) as ei:
        pub.finish_serving()
    assert ei.value.kind == HlsErrorKind.INVALID_CONFIG
    with open(os.path.join(str(tmp_path), "playlist.m3u8")) as f:
        assert "#EXT-X-ENDLIST" in f.read()


def test_hls_https_serving_with_tls(tmp_path: object) -> None:
    """HTTPS (hlss) end-to-end: enable_tls(cert, key) serves the playlist
    over TLS; a stdlib ssl context trusting the fixture cert fetches and
    fully verifies it (the fixture has an IP:127.0.0.1 SAN). Regression:
    enable_tls used to raise HlsError(TLS_DISABLED) because the wheels
    were built without the tls feature."""
    import pathlib
    import ssl

    d = pathlib.Path(__file__).parent / "fixtures" / "tls"
    cert, key = str(d / "cert.pem"), str(d / "key.pem")
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .mode(HlsMode.VOD)
        .enable_tls(cert, key)
        .build()
    )
    pub.push_ts(b"\x47" + b"\x00" * 187)
    pub.cut_segment()
    with pub.finish_serving() as handle:
        port = handle.local_port()
        ctx = ssl.create_default_context(cafile=cert)
        url = f"https://127.0.0.1:{port}/playlist.m3u8"
        with urllib.request.urlopen(url, context=ctx) as resp:  # noqa: S310
            body = resp.read().decode()
        assert "#EXT-X-ENDLIST" in body, body


def test_forced_cuts_stat_default_zero(tmp_path: object) -> None:
    """A fresh publisher reports forced_cuts == 0."""
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .build()
    )
    try:
        assert pub.hls_stats().forced_cuts == 0
    finally:
        pub.finish()


def test_max_segment_duration_ms_builder(tmp_path: object) -> None:
    """The max_segment_duration_ms builder setter builds OK (non-zero cap)."""
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .segment_duration_ms(4000)
        .max_segment_duration_ms(8000)
        .build()
    )
    try:
        assert isinstance(pub, HlsPublisher)
    finally:
        pub.finish()


def test_max_segment_duration_ms_zero_leaves_default(tmp_path: object) -> None:
    """Passing 0 leaves the library default (no reset-to-None); builds OK."""
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .max_segment_duration_ms(0)
        .build()
    )
    try:
        assert isinstance(pub, HlsPublisher)
    finally:
        pub.finish()


_VIDEO_WITH_A_MAXIMUM = """
import sys
from tstrans.hls import HlsPublisher, MuxPublisher
from tstrans.mpegts import MuxerProgramConfigBuilder, Pts90khz, VideoCodec
pub = (
    HlsPublisher.builder().no_server().output_dir(sys.argv[1])
    .segment_duration_ms(1000).max_segment_duration_ms(1500).build()
)
program = MuxerProgramConfigBuilder(1, 0x100).add_video(0x101, VideoCodec.H264).build()
mp = MuxPublisher.with_config_hls(pub, program)
for pts in (0, 3000):
    mp.push_video(bytes.fromhex(sys.argv[2]), pts=Pts90khz.from_raw(pts), key_frame=True)
mp.finish_into_publisher().finish()
"""


def test_max_segment_duration_with_video_warns_once(tmp_path: object) -> None:
    """Video leaves the setting unused; one log line says so.

    In a child process: the log bridge is installed once, at import.
    """
    child = subprocess.run(
        [sys.executable, "-c", _VIDEO_WITH_A_MAXIMUM, str(tmp_path), NAL_IDR.hex()],
        env={**os.environ, "TSTRANS_LOG": "warn"},
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert child.returncode == 0, child.stderr
    warned = [line for line in child.stderr.splitlines() if "max_segment_duration" in line]
    assert len(warned) == 1, child.stderr
    assert "WARN" in warned[0] and str(tmp_path) not in warned[0], warned[0]


def test_server_handle_shutdown_is_idempotent(tmp_path: object) -> None:
    """Explicit shutdown() works and a following context-exit is a no-op."""
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .mode(HlsMode.VOD)
        .build()
    )
    pub.push_ts(b"\x47" + b"\x00" * 187)
    pub.cut_segment()
    handle = pub.finish_serving()
    handle.shutdown()
    handle.close()  # alias; idempotent no-op after shutdown


# --------------------------------------------------------------------------- #
# Addresses                                                                   #
# --------------------------------------------------------------------------- #


def test_publisher_local_addr_is_a_tuple(tmp_path: object) -> None:
    pub = HlsPublisher.builder().bind("127.0.0.1:0").output_dir(str(tmp_path)).build()
    try:
        host, port = pub.local_addr()
        assert host == "127.0.0.1"
        assert isinstance(port, int) and port > 0
        assert pub.local_port() == port
    finally:
        pub.finish()


def test_local_port_is_none_without_a_server(tmp_path: object) -> None:
    pub = (
        HlsPublisher.builder()
        .no_server()
        .output_dir(str(tmp_path))
        .mode(HlsMode.EVENT)
        .build()
    )
    try:
        assert pub.local_addr() is None
        assert pub.local_port() is None
    finally:
        pub.finish()


def test_server_handle_local_addr_is_a_tuple(tmp_path: object) -> None:
    pub = (
        HlsPublisher.builder()
        .bind("127.0.0.1:0")
        .output_dir(str(tmp_path))
        .mode(HlsMode.VOD)
        .build()
    )
    pub.push_ts(TS_TWO_PACKETS)
    pub.cut_segment()
    with pub.finish_serving() as handle:
        host, port = handle.local_addr()
        assert host == "127.0.0.1"
        assert isinstance(port, int) and port == handle.local_port()


# --------------------------------------------------------------------------- #
# MuxPublisher: data and MISP video                                           #
# --------------------------------------------------------------------------- #


def _segment_events(d: str) -> list[object]:
    """Every demux event of the segments written to `d`, in order."""
    data = b""
    for seg in sorted(glob.glob(os.path.join(d, "*.ts"))):
        with open(seg, "rb") as f:
            data += f.read()
    assert data, "no segments produced"
    dm = Demuxer(DemuxerConfig())
    dm.feed(data)
    dm.flush()
    return list(dm)


def _nal(nal_type: int, nri: int, body: bytes) -> bytes:
    return b"\x00\x00\x00\x01" + bytes([(nri << 5) | nal_type]) + body


# AUD + SPS + PPS + IDR: a keyframe access unit the MISP SEI is spliced into.
H264_KEY_AU = (
    _nal(9, 0b00, b"\xf0")
    + _nal(7, 0b11, b"\x42\xc0\x28")
    + _nal(8, 0b11, b"\xce\x38")
    + _nal(5, 0b11, b"\x88\x84\x0a")
)


def test_push_data_reaches_its_pid(tmp_path: object) -> None:
    d = str(tmp_path)
    pub = HlsPublisher.builder().no_server().output_dir(d).mode(HlsMode.EVENT).build()
    mp = MuxPublisher.with_config_hls(pub, _video_data_program())
    payload = b"\x01\x02\x03\x04data-record"
    mp.push_video(H264_KEY_AU, pts=Pts90khz.from_raw(90_000), key_frame=True)
    mp.push_data(payload, pts=Pts90khz.from_raw(90_000))
    mp.cut_segment()
    mp.finish_into_publisher().finish()

    samples = [e for e in _segment_events(d) if isinstance(e, DemuxEvent.UnknownSample)]
    assert [(s.stream.pid, s.stream_type, s.payload, s.pts.raw) for s in samples] == [
        (0x1F0, 0x06, payload, 90_000)
    ]


def test_push_video_misp_recovers_the_timestamp(tmp_path: object) -> None:
    d = str(tmp_path)
    pub = HlsPublisher.builder().no_server().output_dir(d).mode(HlsMode.EVENT).build()
    mp = MuxPublisher.with_config_hls(pub, _video_program())
    misp = MispTimestamp.micros(0xDEAD_BEEF_0000_0001, 0x3F)
    mp.push_video_misp(H264_KEY_AU, pts=Pts90khz.from_raw(0), key_frame=True, misp=misp)
    mp.cut_segment()
    mp.finish_into_publisher().finish()

    videos = [e for e in _segment_events(d) if isinstance(e, DemuxEvent.Video)]
    assert videos, "no video access unit demuxed"
    found = extract_misp_timestamp(videos[0].raw, VideoCodec.H264)
    assert found is not None, "no MISP SEI in the demuxed access unit"
    assert (found.value, found.time_status) == (misp.value, misp.time_status)


def test_push_video_misp_needs_one_video_stream(tmp_path: object) -> None:
    pub = HlsPublisher.builder().no_server().output_dir(str(tmp_path)).mode(HlsMode.EVENT).build()
    two = (
        MuxerProgramConfigBuilder(1, 0x100)
        .add_video(0x101, VideoCodec.H264)
        .add_video(0x102, VideoCodec.H264)
        .build()
    )
    mp = MuxPublisher.with_config_hls(pub, two)
    with pytest.raises(MuxError) as ei:
        mp.push_video_misp(
            H264_KEY_AU,
            pts=Pts90khz.from_raw(0),
            key_frame=True,
            misp=MispTimestamp.micros(1, 0x1F),
        )
    assert ei.value.kind == MuxErrorKind.INVALID_USAGE
    mp.finish_into_publisher().finish()
