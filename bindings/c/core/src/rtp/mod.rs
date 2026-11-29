//! `tst_rtp_*` C ABI entry points. Gated on `feature = "rtp"`.
//!
//! This module exposes constructors that open RTP transports and return
//! new opaque handle types (`TstRtpSender`, `TstRtpReceiver`,
//! `TstRtpMuxSender`, `TstRtpDemuxReceiver`). Once open, callers use the
//! handle-specific data-path entry points in the sub-modules below.
//! Each handle has its own `_close` entry point to free it.
//!
//! URL form accepted: `rtp://host:port[?key=value&...]`
//! See `tst_rtp::RtpUrl` for the recognized query keys (ttl, iface,
//! pkt_size, ssrc).

pub(crate) mod url;

/// Construction-constant side channel of the two RTP receive handles: the
/// transport's end-reason cell and its RTP counters, captured BEFORE the
/// transport moves into the shell and read lock-free by `_end_reason` and
/// `_get_source_rejected` (a parked receive holds the data-path lock). Lives
/// in `CHandle::snapshot()`, never in the slot.
pub(crate) struct RtpRecvSnap {
    pub(crate) end_reason: tst_core::transport::EndReasonHandle,
    pub(crate) rtp_stats: tst_rtp::RtpStatsHandle,
}

impl RtpRecvSnap {
    /// The snapshot of `t`, taken before it moves into a shell.
    pub(crate) fn of(t: &tst_rtp::RtpRecvTransport) -> Self {
        Self {
            end_reason: t.end_reason_handle(),
            rtp_stats: t.stats_handle(),
        }
    }
}

/// Body of both `tst_rtp_*_get_source_rejected`: `snap` is the handle's
/// construction-time snapshot (`None` for a null handle).
///
/// # Safety
/// `out` is NULL or writable.
pub(crate) unsafe fn read_source_rejected(snap: Option<&RtpRecvSnap>, out: *mut u64) -> i32 {
    crate::panic::ffi_catch(crate::error::TstError::Internal as i32, || {
        let Some(snap) = snap else {
            crate::error::set_last_error(
                crate::error::TstError::InvalidConfig,
                "null rtp receiver pointer",
            );
            return crate::error::TstError::InvalidConfig as i32;
        };
        if out.is_null() {
            crate::error::set_last_error(crate::error::TstError::InvalidConfig, "null out pointer");
            return crate::error::TstError::InvalidConfig as i32;
        }
        // SAFETY: non-null per the guard above.
        unsafe { *out = snap.rtp_stats.stats().source_rejected };
        0
    })
}

pub mod sender;
pub mod receiver;
pub mod mux_sender;
pub mod demux_receiver;

pub use crate::stream_end_reason::TstStreamEndReason;
pub use demux_receiver::{
    TstRtpDemuxReceiver, tst_rtp_demux_receiver_cancel, tst_rtp_demux_receiver_close,
    tst_rtp_demux_receiver_end_reason, tst_rtp_demux_receiver_get_socket_stats,
    tst_rtp_demux_receiver_get_source_rejected, tst_rtp_demux_receiver_get_stats,
    tst_rtp_demux_receiver_get_stream_codec_stats,
    tst_rtp_demux_receiver_get_stream_last_seen_micros, tst_rtp_demux_receiver_get_stream_stats,
    tst_rtp_demux_receiver_get_ts_bytes_demuxed, tst_rtp_demux_receiver_next_event,
    tst_rtp_demux_receiver_open, tst_rtp_demux_receiver_reset_stats,
};
pub use mux_sender::{
    TstRtpMuxSender, tst_rtp_mux_sender_cancel, tst_rtp_mux_sender_close,
    tst_rtp_mux_sender_finish, tst_rtp_mux_sender_get_mux_sender_stats,
    tst_rtp_mux_sender_get_socket_stats, tst_rtp_mux_sender_get_stream_codec_stats,
    tst_rtp_mux_sender_open, tst_rtp_mux_sender_push_audio, tst_rtp_mux_sender_push_audio_to,
    tst_rtp_mux_sender_push_klv, tst_rtp_mux_sender_push_klv_to, tst_rtp_mux_sender_push_subtitle,
    tst_rtp_mux_sender_push_subtitle_to, tst_rtp_mux_sender_push_video,
    tst_rtp_mux_sender_push_video_to, tst_rtp_mux_sender_reset_stats,
};
pub use receiver::{
    TstRtpReceiver, tst_rtp_receiver_cancel, tst_rtp_receiver_close, tst_rtp_receiver_end_reason,
    tst_rtp_receiver_get_socket_stats, tst_rtp_receiver_get_source_rejected,
    tst_rtp_receiver_get_stats, tst_rtp_receiver_recv_ts, tst_rtp_receiver_reset_stats,
    tst_rtp_recv_open,
};
pub use sender::{
    TstRtpSender, tst_rtp_sender_cancel, tst_rtp_sender_close, tst_rtp_sender_flush,
    tst_rtp_sender_get_socket_stats, tst_rtp_sender_get_stats, tst_rtp_sender_open,
    tst_rtp_sender_reset_stats, tst_rtp_sender_send_ts,
};

/// A parsed `rtp://` URL → an RTP send socket, recording `TST_E_RTP_TRANSPORT`.
pub(crate) fn connect(url: tst_rtp::RtpUrl) -> Option<tst_rtp::RtpTransport> {
    tst_rtp::RtpTransport::connect_with(&url)
        .map_err(|e| {
            crate::error::set_last_error(
                crate::error::TstError::RtpTransport,
                &format!("rtp connect: {e}"),
            )
        })
        .ok()
}

/// A parsed `rtp://` URL → an RTP receive transport.
pub(crate) fn listen(url: tst_rtp::RtpUrl) -> Option<tst_rtp::RtpRecvTransport> {
    tst_rtp::RtpRecvTransport::listen_with(&url)
        .map_err(|e| {
            crate::error::set_last_error(
                crate::error::TstError::RtpTransport,
                &format!("rtp listen: {e}"),
            )
        })
        .ok()
}
