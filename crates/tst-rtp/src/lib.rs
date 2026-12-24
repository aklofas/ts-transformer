#![doc = include_str!("../README.md")]
//!
//! TS Transformer RTP transport — two payload shapes over RTP/RTSP:
//!
//! - **MPEG-TS-over-RTP (RFC 2250, PT=33):** an enclosing MPEG-TS stream rides
//!   a single RTP flow. Use [`RtpTransport`] / [`RtpRecvTransport`] (raw) or
//!   the `MuxSender<RtpTransport>` / `DemuxReceiver<RtpRecvTransport>` shells
//!   from `tst_pipeline`.
//!
//! - **H.264-over-RTP (RFC 6184):** a bare H.264 elementary stream rides an RTP
//!   flow with a dynamic payload type. Use [`H264Receiver`] (direct UDP) or the
//!   RTSP path [`RtspClient::setup_h264_auto`] → [`RtspSession::into_h264_receiver`].
//!
//! Both shapes share the RTSP/1.0 client and server for
//! negotiated unicast / multicast / TCP-interleaved sessions. The client
//! also publishes: [`RtspClient::announce`], [`RtspClient::setup_record`]
//! and [`RtspClient::record`] (or [`RtspPush::connect`] for all three) give
//! an [`RtspPush`], which sends MPEG-TS, or an H.264 or H.265 track and
//! an optional KLV track (RFC 6597), to a server on the RTSP connection.
//! RTSP/2.0 (RFC 7826)
//! requests are handled on the RFC 7826-compatible subset shared with RTSP/1.0;
//! the server does not implement RTSP/2.0-only features (e.g. pipelining,
//! REDIRECT, per-request timeouts). RTCP is received by an RTSP client on
//! its TCP-interleaved (RFC 7826 §14) sessions and on its UDP sessions, and
//! by the server's publish ingest; peer RR populates
//! `socket_stats().packets_lost_send` from the cumulative-lost field;
//! `socket_stats().rtt_us` stays 0. An [`RtspPush`] sends RTCP sender
//! reports for each of its tracks, and an RTSP client's UDP session sends
//! receiver reports; no other transport sends RTCP, and a plain `rtp://`
//! receiver reads none.
//!
//! This crate provides the RTP-specific concrete types. The
//! [`Transport`](tst_core::transport::Transport) /
//! [`RecvTransport`](tst_core::transport::RecvTransport) traits themselves
//! live in [`tst_core`]; the transport-agnostic Sender/Receiver shells
//! live in `tst_pipeline`.
//!
//! Everything above is a sync facade — no async runtime, no tokio. The one
//! exception is `RtspServer` (only present when the `rtsp-server` feature
//! is on, which is the default), which runs an internal tokio Runtime
//! behind its own sync facade; tokio only enters this crate's dependency
//! tree through that feature. See the README's "Feature flags" section for
//! the tokio-free client-only build.

// The integration tests' fixtures, which unit tests use too, name the crate.
#[cfg(all(test, feature = "rtsp-server"))]
extern crate self as tst_rtp;

pub mod cancel;
pub(crate) mod clock;
pub mod depay;
pub mod error;
pub mod h264;
pub mod h265;
pub mod klv;
pub mod opener;
pub mod packet;
pub mod rtcp;
pub mod rtsp;
pub mod sdp;
pub(crate) mod timestamp;
pub mod transport;
pub mod url;

mod binding_kind;

// RTP transport.
pub use cancel::RtpCancelHandle;
pub use packet::{Parsed, RTP_HEADER_LEN, RtpHeader, RtpParseError};
pub use transport::{RtpConnectError, RtpRecvTransport, RtpStats, RtpStatsHandle, RtpTransport};
pub use url::{DEFAULT_PKT_SIZE, MAX_PKT_SIZE, RtpUrl, RtpUrlError};

// RTSP client.
pub use error::RtspError;
pub use rtcp::ingest::SrAnchor;
pub use rtcp::stats::RtcpStats;
pub use rtcp::{ReceiverReport, ReportBlock, RtcpError, RtcpPacketType, SdesPacket, SenderReport};
pub use rtsp::auth::AuthSchemes;
pub use rtsp::client::builder::RtspClientBuilder;
pub use rtsp::client::builder::RtspMediaSource;
pub use rtsp::client::options_describe::OptionsResponse;
pub use rtsp::client::play::RtpInfo;
pub use rtsp::client::push::{
    PUSH_MP2T_MAX_PAYLOAD, PushCloseOutcome, PushDescription, PushError, PushStats,
    PushStatsHandle, RtspPush, VideoTrack,
};
pub use rtsp::client::session::RtspSession;
pub use rtsp::client::{RtspCancelHandle, RtspClient};
pub use rtsp::transport_negotiation::RtspTransportKind;
pub use sdp::{Sdp, SdpConnection, SdpMedia};
/// Re-export: the credential type accepted by
/// [`RtspClientBuilder::auth`](crate::RtspClientBuilder::auth) — consumers
/// need not depend on the `secrecy` crate directly (`password.into()`
/// worked before but was non-obvious).
pub use secrecy::SecretString;
pub use url::{RtspScheme, RtspTransportPref, RtspUrl, RtspVersion};

// H.264 RTP payload format (RFC 6184).
pub use h264::{
    H264Au, H264Depacketizer, H264DepayConfig, H264DepayStats, H264Receiver, ParameterSetInjection,
};

// RTSP server (requires the `rtsp-server` feature, default-on). The error
// enums stay unconditional — they have no tokio dependency, so gating them
// would only fragment the error surface for no benefit.
pub use error::{MountError, RtspServerError};
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::builder::AuthScheme;
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::builder::RtspServerBuilder;
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::cancel::RtspServerCancelHandle;
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::mount::{MountHandle, MountKind, MountStats};
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::mount_rules::{
    MountCredential, MountPolicy, MountRule, MountRuleAuthFailures, MountRuleError, MountRules,
    RefuseStatus,
};
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::publish::{
    ClockAlignment, PublishMountConfig, PublishMountHandle, PublishMountStats, PublishShape,
    PublisherInfo,
};
#[cfg(feature = "rtsp-server")]
pub use rtsp::server::{RtspServer, ServerStats};

#[cfg(test)]
mod tests {
    /// `RtspClient` / `RtspSession` / `RtspPush` / `H264Receiver` are documented as
    /// `Send` (see each type's rustdoc) — this is the compile-time guard:
    /// a change that drops `Send` here fails to compile, so the guarantee
    /// can't regress silently.
    #[test]
    fn send_bound_is_a_public_guarantee() {
        fn assert_send<T: Send>() {}
        assert_send::<crate::RtspClient>();
        assert_send::<crate::RtspSession>();
        assert_send::<crate::RtspPush>();
        assert_send::<crate::H264Receiver>();
    }
}
