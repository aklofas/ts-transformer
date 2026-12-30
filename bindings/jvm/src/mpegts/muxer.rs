//! JNI surface for `org.tstrans.mpegts.Muxer` — the offline byte-feeding muxer.
//!
//! Wraps `tst_core::mpegts::mux::Muxer`. `nOpen` marshals the parallel-array
//! config description (one entry per elementary stream, decoded by Java enum
//! `code()`) into a [`MuxerConfig`] via the `tst_core` builders, registers
//! the [`Muxer`], and returns its opaque registry key as a `jlong` handle. The push family
//! (`nPushVideo` / `nPushVideoWire` / `nPushKlv` / `nPushAudio` / `nPushSubtitle` /
//! `nPushData` / `nPushDataTo` / `nPushVideoTo` / `nPushVideoWireTo` /
//! `nPushVideoToWithDts` / `nPushVideoWireToWithDts` /
//! `nPushVideoMispTo` / `nPushVideoMispToWithDts` /
//! `nPushKlvTo` / `nPushAudioTo` / `nPushSubtitleTo`) reads the Java `byte[]`,
//! calls the matching `Muxer::push_*`,
//! and maps any [`MuxError`] to a thrown `org.tstrans.MuxException` via
//! [`throw_mux_error`]. `nDataHandles` returns the configured data-stream
//! handles as a `long[]` of packed raws. `nPull` drains TS
//! packets into the caller's `byte[]`; `nPending` / `nCapacity` report queue
//! depth; `nClose` removes the muxer from the registry and drops it.
//!
//! The `MuxError` → `MuxException.Kind` mapping mirrors tst-py's
//! `mux_error_to_pyerr` decision-for-decision: it routes via the 5-variant
//! [`MuxErrorKind`] (`MuxError::kind()`), NOT a per-variant inline match.
//!
//! Handle convention: the `jlong` is an opaque key into a per-type
//! [`crate::handle::HandleRegistry`] over the [`Muxer`]; per-call methods lease
//! via `REGISTRY.with` (mapping a closed/absent handle to a thrown
//! `IllegalStateException`), and `nClose` takes + drops via `REGISTRY.close`
//! (atomic + idempotent, so a double `close()` is UAF/double-free-safe). All JNI
//! array-read failures fail closed (a thrown `MuxException`/`RuntimeException` +
//! a Rust default), never an `.unwrap()` panic across the FFI boundary.

use crate::jutil::FindClass;
use crate::panic::jni_native;
use std::sync::LazyLock;

use jni::Env;
use jni::jni_str;
use jni::objects::{JBooleanArray, JByteArray, JIntArray, JLongArray};
use jni::sys::{jboolean, jint, jlong};

use tst_core::error::MuxError;
use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{
    AudioCodec, AudioStreamHandle, Av1CarriageMode, DataStreamHandle, KlvStreamHandle,
    KlvStreamType, MuxStreamKind, Muxer, MuxerConfig, MuxerProgramConfigBuilder, SubtitleCodec,
    SubtitleStreamHandle, VideoCodec, VideoStreamHandle,
};

use crate::error::throw_mux;
use crate::handle::HandleRegistry;
use crate::jutil::decode_stream_handle;
use tst_pipeline::binding::BindingErrorKind;
use tst_pipeline::binding::kind::kind_of_mux;

/// Per-type leased-handle registry for `org.tstrans.mpegts.Muxer`.
static REGISTRY: LazyLock<HandleRegistry<Muxer>> = LazyLock::new(HandleRegistry::new);

jni_native! {
    /// `org.tstrans.mpegts.Muxer.nOpen(...)` — build a configured [`Muxer`] from the
    /// parallel-array config description and hand the JVM an opaque registry key as a
    /// `jlong` handle. Returns `0` (with a pending `MuxException`) on any config or
    /// marshalling failure.
    ///
    /// The per-stream arrays (`stream_pids` / `stream_kinds` / `stream_codecs` /
    /// `stream_type_codes` / `stream_carries_pts`) are decoded by Java enum
    /// `code()` (`stream_type_codes` is the raw PMT stream_type byte for kind=data)
    /// — see the `*_codec` / `klv_type` / `av1_mode` mappers below for the exact
    /// code → Rust-enum contract.
    #[allow(clippy::too_many_arguments)]
    fn Java_org_tstrans_mpegts_Muxer_nOpen<'local>(
        env,
        _class,
        program_number: jint,
        pmt_pid: jint,
        pcr_pid: jint,
        pcr_interval_ms: jint,
        pcr_lead_ms: jint,
        psi_interval_ms: jint,
        buffer_packets: jint,
        av1_carriage: jint,
        transport_stream_id: jint,
        psi_version_base: jint,
        stream_pids: JIntArray<'local>,
        stream_kinds: JIntArray<'local>,
        stream_codecs: JIntArray<'local>,
        stream_type_codes: JIntArray<'local>,
        stream_carries_pts: JBooleanArray<'local>,
        data_desc_bytes: JByteArray<'local>,
        data_desc_lens: JIntArray<'local>,
    ) -> jlong = 0 => {
        // Build the MuxerConfig from the parallel arrays via the shared helper (a
        // pending MuxException is already thrown on `Err(())`).
        let cfg = match build_muxer_config_from_arrays(
            env,
            program_number,
            pmt_pid,
            pcr_pid,
            pcr_interval_ms,
            pcr_lead_ms,
            psi_interval_ms,
            buffer_packets,
            av1_carriage,
            transport_stream_id,
            psi_version_base,
            &stream_pids,
            &stream_kinds,
            &stream_codecs,
            &stream_type_codes,
            &stream_carries_pts,
            &data_desc_bytes,
            &data_desc_lens,
        ) {
            Ok(c) => c,
            Err(()) => return 0,
        };
        let mux = match Muxer::new(cfg) {
            Ok(m) => m,
            Err(e) => {
                throw_mux_error(env, &e);
                return 0;
            }
        };
        REGISTRY.insert(mux) as jlong
    }
}

jni_native! {
    /// `nReconfigure(handle, ...config arrays as nOpen...)` — `Muxer::reconfigure`
    /// with the config built as `nOpen` builds it. A refused config throws
    /// `MuxException(CONFIG_INVALID)` and leaves the muxer as it was; a closed
    /// handle is `IllegalStateException`.
    #[allow(clippy::too_many_arguments)]
    fn Java_org_tstrans_mpegts_Muxer_nReconfigure<'local>(
        env,
        _class,
        handle: jlong,
        program_number: jint,
        pmt_pid: jint,
        pcr_pid: jint,
        pcr_interval_ms: jint,
        pcr_lead_ms: jint,
        psi_interval_ms: jint,
        buffer_packets: jint,
        av1_carriage: jint,
        transport_stream_id: jint,
        psi_version_base: jint,
        stream_pids: JIntArray<'local>,
        stream_kinds: JIntArray<'local>,
        stream_codecs: JIntArray<'local>,
        stream_type_codes: JIntArray<'local>,
        stream_carries_pts: JBooleanArray<'local>,
        data_desc_bytes: JByteArray<'local>,
        data_desc_lens: JIntArray<'local>,
    ) = () => {
        let Ok(cfg) = build_muxer_config_from_arrays(
            env,
            program_number,
            pmt_pid,
            pcr_pid,
            pcr_interval_ms,
            pcr_lead_ms,
            psi_interval_ms,
            buffer_packets,
            av1_carriage,
            transport_stream_id,
            psi_version_base,
            &stream_pids,
            &stream_kinds,
            &stream_codecs,
            &stream_type_codes,
            &stream_carries_pts,
            &data_desc_bytes,
            &data_desc_lens,
        ) else {
            return; // MuxException pending
        };
        with_mux_push(env, handle, |mux| mux.reconfigure(cfg));
    }
}

/// Build a [`MuxerConfig`] from the parallel-array config description that both
/// `Muxer::nOpen` and the srt `MuxSender` / `Socket::intoMuxSender` JNI paths
/// marshal in a single call. The per-stream arrays (`stream_pids` /
/// `stream_kinds` / `stream_codecs` / `stream_type_codes` /
/// `stream_carries_pts`) are decoded by Java enum `code()`
/// (`stream_type_codes` doubles as the raw PMT stream_type byte for kind=data)
/// — see the `*_codec` / `klv_type` / `av1_mode` mappers for the exact
/// code → Rust-enum contract. `data_desc_bytes` / `data_desc_lens` carry the
/// PMT descriptor loops: the blob is every descriptor TLV concatenated, stream
/// by stream in stream order and the program loop last; the lens array has one
/// entry per stream (its byte count within the blob, 0 for none) and a last
/// entry for the program loop.
///
/// On ANY config or marshalling failure this throws the matching
/// `MuxException` (or `RuntimeException` for a raw JNI array-read error) and
/// returns `Err(())`; the caller maps that to its own `0` / null return so the
/// pending Java exception propagates at the call site. Byte-exactness with the
/// pre-refactor inline `nOpen` body is load-bearing for the
/// `MuxRoundtripScenarioTest` golden.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_muxer_config_from_arrays<'local>(
    env: &mut Env<'local>,
    program_number: jint,
    pmt_pid: jint,
    pcr_pid: jint,
    pcr_interval_ms: jint,
    pcr_lead_ms: jint,
    psi_interval_ms: jint,
    buffer_packets: jint,
    av1_carriage: jint,
    transport_stream_id: jint,
    psi_version_base: jint,
    stream_pids: &JIntArray<'local>,
    stream_kinds: &JIntArray<'local>,
    stream_codecs: &JIntArray<'local>,
    stream_type_codes: &JIntArray<'local>,
    stream_carries_pts: &JBooleanArray<'local>,
    data_desc_bytes: &JByteArray<'local>,
    data_desc_lens: &JIntArray<'local>,
) -> Result<MuxerConfig, ()> {
    // Read the parallel arrays. On ANY JNI read error, fail closed (throw
    // INTERNAL, return Err) rather than panic across the FFI boundary. `n` is the
    // stream count, taken from `stream_pids`.
    let pids = read_int_array(env, stream_pids).ok_or(())?;
    let n = pids.len();
    let kinds = read_int_array(env, stream_kinds).ok_or(())?;
    let codecs = read_int_array(env, stream_codecs).ok_or(())?;
    let type_codes = read_int_array(env, stream_type_codes).ok_or(())?;
    let carries = read_boolean_array(env, stream_carries_pts).ok_or(())?;
    let desc_blob = match env.convert_byte_array(data_desc_bytes) {
        Ok(b) => b,
        Err(_) => {
            throw_mux(
                env,
                BindingErrorKind::Internal,
                "failed to read byte[] argument",
            );
            return Err(());
        }
    };
    let desc_lens = read_int_array(env, data_desc_lens).ok_or(())?;
    if kinds.len() != n || codecs.len() != n || type_codes.len() != n || carries.len() != n {
        throw_mux(
            env,
            BindingErrorKind::Internal,
            "stream sibling-array length mismatch",
        );
        return Err(());
    }
    if desc_lens.len() != n + 1 {
        throw_mux(
            env,
            BindingErrorKind::Internal,
            "dataDescLens length mismatch",
        );
        return Err(());
    }

    let mut prog = MuxerProgramConfigBuilder::new(program_number as u16, pmt_pid as u16);
    let mut desc_off = 0usize;
    let mut data_idx = 0usize;
    for i in 0..n {
        let Some(descs) = next_descriptor_loop(env, &desc_blob, &mut desc_off, desc_lens[i]) else {
            return Err(());
        };
        let pid = pids[i] as u16;
        // stream kind code: 0=video, 1=klv, 2=audio, 3=subtitle, 4=data.
        match kinds[i] {
            0 => {
                let Some(codec) = video_codec(env, codecs[i]) else {
                    return Err(());
                };
                prog.add_video(pid, codec);
            }
            1 => {
                let Some(ktype) = klv_type(env, type_codes[i]) else {
                    return Err(());
                };
                prog.add_klv(pid, ktype, carries[i]);
            }
            2 => {
                let Some(codec) = audio_codec(env, codecs[i]) else {
                    return Err(());
                };
                prog.add_audio(pid, codec);
            }
            3 => {
                // Subtitle codes 2/3 only (CEA-708 / WebVTT). Codes 0/1 are
                // the DVB codecs the Java builder already rejects (they need config
                // not exposed in the JVM binding); reject defensively if one slips
                // through.
                // Codes pinned by OrdinalContractTest.
                match codecs[i] {
                    2 => {
                        prog.add_subtitle(pid, SubtitleCodec::Cea708Standalone);
                    }
                    3 => {
                        prog.add_subtitle(pid, SubtitleCodec::WebVttInTs);
                    }
                    _ => {
                        throw_mux(
                            env,
                            BindingErrorKind::ConfigInvalid,
                            "DVB subtitle codecs need config not exposed in the JVM binding",
                        );
                        return Err(());
                    }
                }
            }
            4 => {
                let Ok(stream_type) = crate::jutil::checked_u8(
                    env,
                    type_codes[i] as i64,
                    &format!("dataStreams[{data_idx}].streamType"),
                ) else {
                    return Err(());
                };
                prog.add_data(pid, stream_type, carries[i]);
                data_idx += 1;
            }
            _ => {
                throw_mux(
                    env,
                    BindingErrorKind::Internal,
                    "unknown stream kind ordinal",
                );
                return Err(());
            }
        }
        // Stream `i` was added just above, so its absolute index is `i`.
        if let Some(descs) = descs
            && let Err(e) = prog.stream_descriptors_for_stream(i, descs)
        {
            throw_mux_error(env, &e);
            return Err(());
        }
    }
    let Some(program_descs) = next_descriptor_loop(env, &desc_blob, &mut desc_off, desc_lens[n])
    else {
        return Err(());
    };
    if let Some(descs) = program_descs {
        prog.program_descriptors(descs);
    }

    // `pcr_pid < 0` means "auto-resolve" — leave the builder default; `>= 0`
    // pins the PCR PID explicitly.
    if pcr_pid >= 0 {
        prog.pcr_pid(pcr_pid as u16);
    }

    // Neither has a maximum in the core that would refuse the wrapped value
    // of a negative Java int.
    for (field, value) in [
        ("psiIntervalMs", psi_interval_ms),
        ("bufferPackets", buffer_packets),
    ] {
        if value < 0 {
            throw_mux(
                env,
                BindingErrorKind::ConfigInvalid,
                &format!("{field} must not be negative, got {value}"),
            );
            return Err(());
        }
    }

    let mut b = MuxerConfig::builder();
    b.add_program(prog.build());
    b.pcr_interval_ms(pcr_interval_ms as u32);
    b.pcr_lead_ms(pcr_lead_ms as u32);
    b.psi_interval_ms(psi_interval_ms as u32);
    b.buffer_packets(buffer_packets as usize);
    let Some(carriage) = av1_mode(env, av1_carriage) else {
        return Err(());
    };
    b.av1_carriage(carriage);
    // The Java builder range-checks both; a value that still does not fit is
    // refused here rather than truncated.
    let Ok(tsid) = crate::jutil::checked_u16(env, transport_stream_id as i64, "transportStreamId")
    else {
        return Err(());
    };
    let Ok(base) = crate::jutil::checked_u8(env, psi_version_base as i64, "psiVersionBase") else {
        return Err(());
    };
    b.transport_stream_id(tsid);
    b.psi_version_base(base);
    match b.build() {
        Ok(c) => Ok(c),
        Err(e) => {
            throw_mux_error(env, &e);
            Err(())
        }
    }
}

jni_native! {
    /// `nPushVideo(handle, nal, pts, keyFrame)` — push one Annex-B access unit.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideo<'local>(
        env,
        _class,
        handle: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(buf) = read_mux_bytes(env, &nal) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video(&buf, Pts90khz::new(pts), key_frame)
        });
    }
}

jni_native! {
    /// `nPushVideoWire(handle, wire, pts, keyFrame)` — pass-through push of an
    /// already-carried on-wire video AU. Emits `wire` verbatim — no Annex-B
    /// start-code validation, no AV1 OBU re-wrapping. Mirrors the C ABI's
    /// `tst_muxer_push_video_wire`: resolves the single configured video stream
    /// handle via `video_handles()` and then calls `push_video_wire_to`.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoWire<'local>(
        env,
        _class,
        handle: jlong,
        wire: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(buf) = read_mux_bytes(env, &wire) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            // Single-stream resolution: same ambiguity contract as push_video /
            // C ABI's tst_muxer_push_video_wire.
            let handles = mux.video_handles();
            match handles.as_slice() {
                [h] => mux.push_video_wire_to(*h, &buf, Pts90khz::new(pts), key_frame),
                _ => Err(MuxError::AmbiguousTarget {
                    kind: MuxStreamKind::Video,
                    count: handles.len(),
                }),
            }
        });
    }
}

jni_native! {
    /// `nPushKlv(handle, klv, pts, metadataServiceId)` — push one KLV blob. The
    /// muxer auto-wraps the AU-cell header for synchronous-metadata streams; the
    /// caller passes raw KLV LS bytes.
    fn Java_org_tstrans_mpegts_Muxer_nPushKlv<'local>(
        env,
        _class,
        handle: jlong,
        klv: JByteArray<'local>,
        pts: jlong,
        metadata_service_id: jint,
    ) = () => {
        let Some(buf) = read_mux_bytes(env, &klv) else {
            return;
        };
        // `metadata_service_id` is `u8` in `Muxer::push_klv` (spec default 0x00).
        let Ok(service_id) =
            crate::jutil::checked_u8(env, metadata_service_id as i64, "metadataServiceId")
        else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_klv(&buf, Pts90khz::new(pts), service_id)
        });
    }
}

jni_native! {
    /// `nPushAudio(handle, frames, pts)` — push one audio access unit.
    fn Java_org_tstrans_mpegts_Muxer_nPushAudio<'local>(
        env,
        _class,
        handle: jlong,
        frames: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(buf) = read_mux_bytes(env, &frames) else {
            return;
        };
        with_mux_push(env, handle, |mux| mux.push_audio(&buf, Pts90khz::new(pts)));
    }
}

jni_native! {
    /// `nPushSubtitle(handle, pts, payload)` — push one subtitle access unit. Note
    /// the `(pts, payload)` arg order on `Muxer::push_subtitle`.
    fn Java_org_tstrans_mpegts_Muxer_nPushSubtitle<'local>(
        env,
        _class,
        handle: jlong,
        pts: jlong,
        payload: JByteArray<'local>,
    ) = () => {
        let Some(buf) = read_mux_bytes(env, &payload) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_subtitle(Pts90khz::new(pts), &buf)
        });
    }
}

jni_native! {
    /// `nPushData(handle, data, pts)` — pass-through push onto the lone configured
    /// data stream. No AU-cell wrap, no framing; one push = one PES on stream_id
    /// `0xBD` (`private_stream_1`). `pts` is written into the PES header only for
    /// `carries_pts` streams but always drives PSI/PCR pacing.
    fn Java_org_tstrans_mpegts_Muxer_nPushData<'local>(
        env,
        _class,
        handle: jlong,
        data: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(buf) = read_mux_bytes(env, &data) else {
            return;
        };
        with_mux_push(env, handle, |mux| mux.push_data(&buf, Pts90khz::new(pts)));
    }
}

jni_native! {
    /// `nPushDataTo(handle, streamHandleRaw, data, pts)` — pass-through push onto a
    /// specific data stream. The raw handle is validated via
    /// `DataStreamHandle::try_from_raw` (Java's `fromRaw` does no validation), so a
    /// malformed (bad bit-layout) or out-of-range handle surfaces as `MuxException(INVALID_USAGE)` here.
    fn Java_org_tstrans_mpegts_Muxer_nPushDataTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        data: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        // Reject any jlong outside the packed-u32 handle layout (negative, > u32,
        // or high bits set within u32) up front, rather than truncating.
        let Some(h) = decode_stream_handle(stream_handle_raw, DataStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid data stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &data) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_data_to(h, &buf, Pts90khz::new(pts))
        });
    }
}

jni_native! {
    /// `nPushVideoTo(handle, streamHandleRaw, nal, pts, keyFrame)` — targeted
    /// Annex-B AU push. The raw stream handle is validated via
    /// `VideoStreamHandle::try_from_raw`; a malformed (bad bit-layout) or out-of-range handle surfaces as
    /// `MuxException(INVALID_USAGE)` here.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, VideoStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid video stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &nal) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video_to(h, &buf, Pts90khz::new(pts), key_frame)
        });
    }
}

jni_native! {
    /// `nPushVideoWireTo(handle, streamHandleRaw, wire, pts, keyFrame)` — targeted
    /// on-wire AU push (emits `wire` verbatim, no Annex-B validation or AV1
    /// re-wrapping). The raw stream handle is validated via
    /// `VideoStreamHandle::try_from_raw`.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoWireTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        wire: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, VideoStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid video stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &wire) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video_wire_to(h, &buf, Pts90khz::new(pts), key_frame)
        });
    }
}

jni_native! {
    /// `nPushVideoToWithDts(handle, streamHandleRaw, nal, pts, dts, keyFrame)` —
    /// targeted Annex-B AU push with an explicit decode timestamp. The raw stream
    /// handle is validated via `VideoStreamHandle::try_from_raw`; a malformed
    /// (bad bit-layout) or out-of-range handle surfaces as `MuxException(INVALID_USAGE)`.
    /// The PES header will carry `PTS_DTS_flags = '11'`, enabling demux of a non-null
    /// `DemuxEvent.Video.dts`.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoToWithDts<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        dts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, VideoStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid video stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &nal) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video_to_with_dts(
                h,
                &buf,
                Pts90khz::new(pts),
                Pts90khz::new(dts),
                key_frame,
            )
        });
    }
}

jni_native! {
    /// `nPushVideoWireToWithDts(handle, streamHandleRaw, wire, pts, dts, keyFrame)` —
    /// targeted on-wire AU push with an explicit decode timestamp. Emits `wire`
    /// verbatim — no Annex-B validation or AV1 re-wrapping. The raw stream handle is
    /// validated via `VideoStreamHandle::try_from_raw`.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoWireToWithDts<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        wire: JByteArray<'local>,
        pts: jlong,
        dts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, VideoStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid video stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &wire) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video_wire_to_with_dts(
                h,
                &buf,
                Pts90khz::new(pts),
                Pts90khz::new(dts),
                key_frame,
            )
        });
    }
}

jni_native! {
    /// `nPushVideoMispTo(handle, streamHandleRaw, nal, pts, keyFrame, kind, timeStatus, value)` —
    /// targeted Annex-B AU push with a MISB ST 0604 MISP timestamp SEI spliced
    /// before the first VCL NAL. `kind` is the `MispTimeKind` code (0=MICRO,
    /// 1=NANO); `value` is treated as unsigned 64-bit (bit-pattern reinterpret from
    /// `jlong`). Out-of-range kind → `MuxException(INVALID_USAGE)`. An H.264 stream
    /// with `kind=NANO` → `MuxException(MISP_TIME)` via the Rust `MispTimeError`.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoMispTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
        kind: jint,
        time_status: jint,
        value: jlong,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, VideoStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid video stream handle",
            );
            return;
        };
        let misp = match build_misp(env, kind, time_status, value) {
            Some(m) => m,
            None => return,
        };
        let Some(buf) = read_mux_bytes(env, &nal) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video_misp_to(h, &buf, Pts90khz::new(pts), key_frame, &misp)
        });
    }
}

jni_native! {
    /// `nPushVideoMispToWithDts(handle, streamHandleRaw, nal, pts, dts, keyFrame, kind, timeStatus, value)` —
    /// targeted Annex-B AU push with explicit DTS and MISP SEI splice.
    fn Java_org_tstrans_mpegts_Muxer_nPushVideoMispToWithDts<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        dts: jlong,
        key_frame: jboolean,
        kind: jint,
        time_status: jint,
        value: jlong,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, VideoStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid video stream handle",
            );
            return;
        };
        let misp = match build_misp(env, kind, time_status, value) {
            Some(m) => m,
            None => return,
        };
        let Some(buf) = read_mux_bytes(env, &nal) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_video_misp_to_with_dts(
                h,
                &buf,
                Pts90khz::new(pts),
                Pts90khz::new(dts),
                key_frame,
                &misp,
            )
        });
    }
}

jni_native! {
    /// `nPushKlvTo(handle, streamHandleRaw, klv, pts, metadataServiceId)` —
    /// targeted KLV push. The raw stream handle is validated via
    /// `KlvStreamHandle::try_from_raw`.
    fn Java_org_tstrans_mpegts_Muxer_nPushKlvTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        klv: JByteArray<'local>,
        pts: jlong,
        metadata_service_id: jint,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, KlvStreamHandle::try_from_raw) else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid klv stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &klv) else {
            return;
        };
        let Ok(service_id) =
            crate::jutil::checked_u8(env, metadata_service_id as i64, "metadataServiceId")
        else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_klv_to(h, &buf, Pts90khz::new(pts), service_id)
        });
    }
}

jni_native! {
    /// `nPushAudioTo(handle, streamHandleRaw, frames, pts)` — targeted audio
    /// push. The raw stream handle is validated via
    /// `AudioStreamHandle::try_from_raw`. Note the core's `push_audio_to` takes
    /// `(handle, pts, frames)` — the JNI argument order (frames before pts) matches
    /// the Java-facing API convention; the core call re-orders them.
    fn Java_org_tstrans_mpegts_Muxer_nPushAudioTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        frames: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, AudioStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid audio stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &frames) else {
            return;
        };
        // Core: push_audio_to(handle, pts, frames) — pts before frames.
        with_mux_push(env, handle, |mux| {
            mux.push_audio_to(h, Pts90khz::new(pts), &buf)
        });
    }
}

jni_native! {
    /// `nPushSubtitleTo(handle, streamHandleRaw, pts, payload)` — targeted
    /// subtitle push. The raw stream handle is validated via
    /// `SubtitleStreamHandle::try_from_raw`. Note the `(pts, payload)` arg order
    /// matches the core's `push_subtitle_to`.
    fn Java_org_tstrans_mpegts_Muxer_nPushSubtitleTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        pts: jlong,
        payload: JByteArray<'local>,
    ) = () => {
        let Some(h) = decode_stream_handle(stream_handle_raw, SubtitleStreamHandle::try_from_raw)
        else {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "invalid subtitle stream handle",
            );
            return;
        };
        let Some(buf) = read_mux_bytes(env, &payload) else {
            return;
        };
        with_mux_push(env, handle, |mux| {
            mux.push_subtitle_to(h, Pts90khz::new(pts), &buf)
        });
    }
}

jni_native! {
    /// `nDataHandles(handle)` → `long[]` of all data stream handles (packed `u32`
    /// raws widened to `jlong`), in `addData` declaration order. On a closed/absent
    /// handle throws `IllegalStateException` and returns a null array; on a JNI
    /// alloc/write failure throws an unchecked `RuntimeException` (the Java decl
    /// has no `throws`, so the checked `MuxException` can't be used here) and
    /// returns a null array.
    fn Java_org_tstrans_mpegts_Muxer_nDataHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = REGISTRY.with(handle as u64, |mux| {
            mux.data_handles()
                .into_iter()
                .map(|h| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            closed(env);
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => {
                let _ = env.throw_new(
                    FindClass(jni_str!("java/lang/RuntimeException")),
                    jni_str!("failed to allocate long[] result"),
                );
                return JLongArray::null();
            }
        };
        if arr.set_region(env, 0, &raws).is_err() {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                jni_str!("failed to write long[] result"),
            );
            return JLongArray::null();
        }
        arr
    }
}

jni_native! {
    /// `nVideoHandles(handle)` → `long[]` of all video stream handles (packed `u32`
    /// raws widened to `jlong`), in declaration order. On a closed/absent handle
    /// throws `IllegalStateException`; on a JNI alloc/write failure throws
    /// `RuntimeException`. Mirrors `nDataHandles`.
    fn Java_org_tstrans_mpegts_Muxer_nVideoHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = REGISTRY.with(handle as u64, |mux| {
            mux.video_handles()
                .into_iter()
                .map(|h: VideoStreamHandle| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            closed(env);
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => {
                let _ = env.throw_new(
                    FindClass(jni_str!("java/lang/RuntimeException")),
                    jni_str!("failed to allocate long[] result"),
                );
                return JLongArray::null();
            }
        };
        if arr.set_region(env, 0, &raws).is_err() {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                jni_str!("failed to write long[] result"),
            );
            return JLongArray::null();
        }
        arr
    }
}

jni_native! {
    /// `nAudioHandles(handle)` → `long[]` of all audio stream handles (packed `u32`
    /// raws widened to `jlong`), in declaration order. On a closed/absent handle
    /// throws `IllegalStateException`; on a JNI alloc/write failure throws
    /// `RuntimeException`. Mirrors `nDataHandles`.
    fn Java_org_tstrans_mpegts_Muxer_nAudioHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = REGISTRY.with(handle as u64, |mux| {
            mux.audio_handles()
                .into_iter()
                .map(|h: AudioStreamHandle| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            closed(env);
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => {
                let _ = env.throw_new(
                    FindClass(jni_str!("java/lang/RuntimeException")),
                    jni_str!("failed to allocate long[] result"),
                );
                return JLongArray::null();
            }
        };
        if arr.set_region(env, 0, &raws).is_err() {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                jni_str!("failed to write long[] result"),
            );
            return JLongArray::null();
        }
        arr
    }
}

jni_native! {
    /// `nKlvHandles(handle)` → `long[]` of all KLV stream handles (packed `u32`
    /// raws widened to `jlong`), in declaration order. On a closed/absent handle
    /// throws `IllegalStateException`; on a JNI alloc/write failure throws
    /// `RuntimeException`. Mirrors `nDataHandles`.
    fn Java_org_tstrans_mpegts_Muxer_nKlvHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = REGISTRY.with(handle as u64, |mux| {
            mux.klv_handles()
                .into_iter()
                .map(|h: KlvStreamHandle| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            closed(env);
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => {
                let _ = env.throw_new(
                    FindClass(jni_str!("java/lang/RuntimeException")),
                    jni_str!("failed to allocate long[] result"),
                );
                return JLongArray::null();
            }
        };
        if arr.set_region(env, 0, &raws).is_err() {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                jni_str!("failed to write long[] result"),
            );
            return JLongArray::null();
        }
        arr
    }
}

jni_native! {
    /// `nSubtitleHandles(handle)` → `long[]` of all subtitle stream handles (packed `u32`
    /// raws widened to `jlong`), in declaration order. On a closed/absent handle
    /// throws `IllegalStateException`; on a JNI alloc/write failure throws
    /// `RuntimeException`. Mirrors `nDataHandles`.
    fn Java_org_tstrans_mpegts_Muxer_nSubtitleHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = REGISTRY.with(handle as u64, |mux| {
            mux.subtitle_handles()
                .into_iter()
                .map(|h: SubtitleStreamHandle| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            closed(env);
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => {
                let _ = env.throw_new(
                    FindClass(jni_str!("java/lang/RuntimeException")),
                    jni_str!("failed to allocate long[] result"),
                );
                return JLongArray::null();
            }
        };
        if arr.set_region(env, 0, &raws).is_err() {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                jni_str!("failed to write long[] result"),
            );
            return JLongArray::null();
        }
        arr
    }
}

jni_native! {
    /// `nPull(handle, out)` — drain whole TS packets into the caller's `byte[]`,
    /// returning the number of bytes written (a multiple of 188; `0` if `out` is
    /// under 188 or the queue is empty).
    fn Java_org_tstrans_mpegts_Muxer_nPull<'local>(
        env,
        _class,
        handle: jlong,
        out: JByteArray<'local>,
    ) -> jint = 0 => {
        let out_len = match out.len(env) {
            Ok(l) => l,
            Err(_) => {
                let _ = env.throw_new(FindClass(jni_str!("java/lang/RuntimeException")), jni_str!("failed to read byte[] length"));
                return 0;
            }
        };
        let mut scratch = vec![0u8; out_len];
        let Some(n) = REGISTRY.with_poisoning(handle as u64, |mux| mux.pull(&mut scratch)) else {
            closed(env);
            return 0;
        };
        if n == 0 {
            return 0;
        }
        // jbyte = i8; the byte slice has identical layout. Write the first `n`
        // bytes back into the caller's array.
        // SAFETY: `scratch[..n]` is a live, initialized `[u8]` of length `n`; the
        // i8 view aliases the same bytes (identical size/alignment) and is only
        // read by `set_byte_array_region`.
        let i8_view = unsafe { core::slice::from_raw_parts(scratch.as_ptr() as *const i8, n) };
        if out.set_region(env, 0, i8_view).is_err() {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                jni_str!("failed to write byte[] result"),
            );
            return 0;
        }
        n as jint
    }
}

jni_native! {
    /// `nPending(handle)` — TS packets currently queued.
    fn Java_org_tstrans_mpegts_Muxer_nPending<'local>(env, _class, handle: jlong) -> jlong = 0 => {
        match REGISTRY.with(handle as u64, |mux| mux.pending_packets() as jlong) {
            Some(v) => v,
            None => {
                closed(env);
                0
            }
        }
    }
}

jni_native! {
    /// `nCapacity(handle)` — configured queue capacity in TS packets.
    fn Java_org_tstrans_mpegts_Muxer_nCapacity<'local>(env, _class, handle: jlong) -> jlong = 0 => {
        match REGISTRY.with(handle as u64, |mux| mux.capacity_packets() as jlong) {
            Some(v) => v,
            None => {
                closed(env);
                0
            }
        }
    }
}

jni_native! {
    /// `nClose(handle)` — take + drop the registered [`Muxer`]. Atomic + idempotent
    /// via `REGISTRY.close`, so a double `close()` is UAF/double-free-safe. The
    /// muxer's teardown is a plain drop (no flush/finalize).
    fn Java_org_tstrans_mpegts_Muxer_nClose<'local>(_env, _class, handle: jlong) = () => {
        // The winning close gets the muxer back; it has no extra teardown, so just
        // let it drop here.
        let _ = REGISTRY.close(handle as u64);
    }
}

/// Construct a `MispTimestamp` from the JNI scalar fields (kind code 0/1,
/// timeStatus as a byte, value as unsigned reinterpret). Returns `None`
/// (with a `MuxException(INVALID_USAGE)` thrown) when `kind` is out of range.
pub(crate) fn build_misp(
    env: &mut Env,
    kind: jint,
    time_status: jint,
    value: jlong,
) -> Option<tst_core::codec::misp_time::MispTimestamp> {
    use tst_core::codec::misp_time::MispTimestamp;
    let ts = crate::jutil::checked_u8(env, time_status as i64, "timeStatus").ok()?;
    let v = value as u64;
    // Codes pinned by OrdinalContractTest.
    match kind {
        0 => Some(MispTimestamp::micros(v, ts)),
        1 => Some(MispTimestamp::nanos(v, ts)),
        _ => {
            throw_mux(
                env,
                BindingErrorKind::InvalidUsage,
                "misp kind must be 0 (micro) or 1 (nano)",
            );
            None
        }
    }
}

/// Read a Java `byte[]`, throwing `MuxException(INTERNAL)` on failure.
/// Returns `None` when the read fails (exception already thrown); callers
/// should return early in that case.
fn read_mux_bytes(env: &mut Env, arr: &JByteArray) -> Option<Vec<u8>> {
    match env.convert_byte_array(arr) {
        Ok(b) => Some(b),
        Err(_) => {
            throw_mux(
                env,
                BindingErrorKind::Internal,
                "failed to read byte[] argument",
            );
            None
        }
    }
}

/// Lease the muxer handle, run `op`, and map the outcome to thrown exceptions.
fn with_mux_push(
    env: &mut Env,
    handle: jlong,
    op: impl FnOnce(&mut Muxer) -> Result<(), MuxError>,
) {
    match REGISTRY.with_poisoning(handle as u64, op) {
        Some(Ok(())) => {}
        Some(Err(e)) => throw_mux_error(env, &e),
        None => closed(env),
    }
}

/// Throw `IllegalStateException` for a leased call that found a
/// closed/absent handle — the native-side enforcement of the Java
/// `ensureOpen()` contract.
fn closed(env: &mut Env) {
    crate::error::throw_closed(env, "Muxer");
}

/// Map a `MuxError` to a thrown `org.tstrans.MuxException`, mirroring tst-py's
/// `mux_error_to_pyerr` (route via the 5-variant `MuxErrorKind`). Each
/// inline literal is what the error-mapping ratchet greps for.
pub(crate) fn throw_mux_error(env: &mut Env, e: &MuxError) {
    // The shared classifier, not the coarse `MuxErrorKind` bucket: `InvalidNal`,
    // `KlvTooLarge`, `InvalidAv1Obu` and `MispTime` now get their own members
    // (all four were `INPUT_MALFORMED`); everything else keeps its bucket.
    crate::error::throw_mux(env, kind_of_mux(e), &e.to_string());
}

/// Read a Java `int[]` into a `Vec<i32>`, or throw INTERNAL + return `None` on a
/// JNI read failure.
fn read_int_array(env: &mut Env, arr: &JIntArray) -> Option<Vec<i32>> {
    let len = match arr.len(env) {
        Ok(l) => l,
        Err(_) => {
            throw_mux(
                env,
                BindingErrorKind::Internal,
                "failed to read int[] length",
            );
            return None;
        }
    };
    let mut v = vec![0i32; len];
    if arr.get_region(env, 0, &mut v).is_err() {
        throw_mux(
            env,
            BindingErrorKind::Internal,
            "failed to read int[] region",
        );
        return None;
    }
    Some(v)
}

/// Read a Java `boolean[]` into a `Vec<bool>` (`jboolean` = `bool`), or throw
/// INTERNAL + return `None` on a JNI read failure.
fn read_boolean_array(env: &mut Env, arr: &JBooleanArray) -> Option<Vec<bool>> {
    let len = match arr.len(env) {
        Ok(l) => l,
        Err(_) => {
            throw_mux(
                env,
                BindingErrorKind::Internal,
                "failed to read boolean[] length",
            );
            return None;
        }
    };
    let mut v = vec![false; len];
    if arr.get_region(env, 0, &mut v).is_err() {
        throw_mux(
            env,
            BindingErrorKind::Internal,
            "failed to read boolean[] region",
        );
        return None;
    }
    Some(v)
}

/// Video codec code (`stream_codecs[i]` when kind=video) → [`VideoCodec`].
/// Matches the Java `VideoCodec.code()`. Throws CONFIG_INVALID
/// and returns `None` on any code outside the valid range (0-3); this
/// catches enum drift across binding versions.
fn video_codec(env: &mut Env, code: i32) -> Option<VideoCodec> {
    // Codes pinned by OrdinalContractTest.
    match code {
        0 => Some(VideoCodec::H264),
        1 => Some(VideoCodec::H265),
        2 => Some(VideoCodec::H266),
        3 => Some(VideoCodec::Av1),
        other => {
            throw_mux(
                env,
                BindingErrorKind::ConfigInvalid,
                &format!("unknown VideoCodec code {other}"),
            );
            None
        }
    }
}

/// Audio codec code (`stream_codecs[i]` when kind=audio) → [`AudioCodec`].
/// Matches the Java `AudioCodec.code()`. Throws CONFIG_INVALID
/// and returns `None` on any code outside the valid range (0-3).
fn audio_codec(env: &mut Env, code: i32) -> Option<AudioCodec> {
    // Codes pinned by OrdinalContractTest.
    match code {
        0 => Some(AudioCodec::Mp2),
        1 => Some(AudioCodec::Aac),
        2 => Some(AudioCodec::AacLatm),
        3 => Some(AudioCodec::Ac3),
        other => {
            throw_mux(
                env,
                BindingErrorKind::ConfigInvalid,
                &format!("unknown AudioCodec code {other}"),
            );
            None
        }
    }
}

/// The next descriptor loop of `len` bytes in `blob` at `*off`, split into
/// TLVs: `Some(None)` for an empty loop. A negative length or an offset
/// overflow is `INTERNAL` (a sign-cast would turn it into a huge `usize`; never
/// panic across the FFI boundary), a malformed TLV `CONFIG_INVALID`; both
/// throw and return `None`.
fn next_descriptor_loop(
    env: &mut Env,
    blob: &[u8],
    off: &mut usize,
    len: jint,
) -> Option<Option<Vec<Vec<u8>>>> {
    let Ok(len) = usize::try_from(len) else {
        throw_mux(
            env,
            BindingErrorKind::Internal,
            "negative descriptor loop length",
        );
        return None;
    };
    if len == 0 {
        return Some(None);
    }
    let Some(end) = off.checked_add(len) else {
        throw_mux(
            env,
            BindingErrorKind::Internal,
            "descriptor loop offset overflow",
        );
        return None;
    };
    let Some(descs) = blob.get(*off..end).and_then(split_descriptor_tlvs) else {
        throw_mux(
            env,
            BindingErrorKind::ConfigInvalid,
            "malformed descriptor TLV",
        );
        return None;
    };
    *off = end;
    Some(Some(descs))
}

/// Split a concatenated PMT descriptor loop into individual TLV descriptors
/// (tag, length, payload). `None` on a truncated/overrunning length field.
fn split_descriptor_tlvs(blob: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off < blob.len() {
        let len = *blob.get(off + 1)? as usize;
        let end = off + 2 + len;
        out.push(blob.get(off..end)?.to_vec());
        off = end;
    }
    Some(out)
}

/// KLV stream-type code (`stream_type_codes[i]` when kind=klv) →
/// [`KlvStreamType`]. Matches the Java `KlvStreamType.code()`:
/// 0 = SynchronousMetadata, 1 = PrivateData. Throws CONFIG_INVALID and returns
/// `None` on codes outside 0-1 (code 1 IS valid PrivateData — only
/// truly out-of-range values indicate enum drift).
fn klv_type(env: &mut Env, code: i32) -> Option<KlvStreamType> {
    // Codes pinned by OrdinalContractTest.
    match code {
        0 => Some(KlvStreamType::SynchronousMetadata),
        1 => Some(KlvStreamType::PrivateData),
        other => {
            throw_mux(
                env,
                BindingErrorKind::ConfigInvalid,
                &format!("unknown KlvStreamType code {other}"),
            );
            None
        }
    }
}

/// `av1Carriage` scalar code → [`Av1CarriageMode`]. Matches the Java
/// `Av1CarriageMode.code()`: 0 = Mpeg2TsBinding,
/// 1 = InteropRawObu. Throws CONFIG_INVALID and returns `None` on codes
/// outside 0-1; mirrors the demux path hardened in commit 38d51690.
fn av1_mode(env: &mut Env, code: i32) -> Option<Av1CarriageMode> {
    // Codes pinned by OrdinalContractTest.
    match code {
        0 => Some(Av1CarriageMode::Mpeg2TsBinding),
        1 => Some(Av1CarriageMode::InteropRawObu),
        other => {
            throw_mux(
                env,
                BindingErrorKind::ConfigInvalid,
                &format!("unknown Av1CarriageMode code {other}"),
            );
            None
        }
    }
}
