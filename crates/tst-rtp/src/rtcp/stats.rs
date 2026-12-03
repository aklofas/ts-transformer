//! RTCP-derived counters, exposed alongside [`tst_core::transport::SocketStats`]
//! via `RtpRecvTransport::rtcp_stats`.

use std::time::SystemTime;

use crate::rtcp::ingest::SrAnchor;

/// RTCP-specific protocol counters.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct RtcpStats {
    /// Receiver reports the peer sent to this socket. A peer that only sends
    /// media (a camera, an RTSP server) sends sender reports, not receiver
    /// reports, so a receive-only client reads 0.
    pub rr_packets_received: u64,
    pub sr_packets_received: u64,
    /// Last RR ingest timestamp (system time of `recv`). Like
    /// [`Self::rr_packets_received`], filled only by receiver reports from
    /// the peer.
    pub last_rr_ts: Option<SystemTime>,
    /// Last SR ingest timestamp, of the sender [`Self::last_sr_anchor`]
    /// follows.
    pub last_sr_ts: Option<SystemTime>,
    /// Interarrival jitter in microseconds, from the most recent report
    /// block about our SSRC in a receiver or sender report from the peer.
    pub interarrival_jitter_us: u32,
    /// Q8 fixed-point fraction-lost from the most recent report block about
    /// our SSRC in a receiver or sender report from the peer.
    pub fraction_lost_q8: u8,
    /// Cumulative packets lost reported by peer in the most recent report
    /// block about our SSRC in a receiver or sender report (RFC 3550 §6.4.1
    /// 24-bit field, clamped to >=0). Projected into
    /// [`tst_core::transport::SocketStats::packets_lost_send`] by
    /// [`crate::transport::RtpRecvTransport`]'s `socket_stats`.
    pub cumulative_lost_send: u32,
    /// Always 0, and written by nothing: a round-trip time needs the peer to
    /// echo one of our own sender reports. The RTSP push client sends sender
    /// reports; nothing computes a round-trip time from a receiver report's
    /// LSR / DLSR (see `docs/project/deferred-features.md`, RTCP statistics
    /// reporting).
    /// Projected into
    /// [`tst_core::transport::SocketStats::rtt_us`] by
    /// [`crate::transport::RtpRecvTransport`]'s `socket_stats`.
    pub rtt_us: u32,
    /// Anchor from the last SR of the source the stream follows. On an
    /// RTSP session's MPEG-TS receiver over TCP-interleaved that is the
    /// SSRC the receiver has taken (see
    /// [`crate::transport::RtpRecvTransport`], "One source at a time");
    /// before it has taken one, the first sender whose report arrived
    /// since the route's last SETUP or the client's last PLAY.
    /// [`Self::sr_packets_received`] counts every sender's reports.
    pub last_sr_anchor: Option<SrAnchor>,
    /// Number of RTCP packets dropped due to parse errors.
    pub rr_parse_errors: u64,
    pub sr_parse_errors: u64,
    /// RTCP datagrams dropped on an RTSP client's session over UDP because
    /// they came from another address than the session's media source
    /// (see [`crate::RtspMediaSource`]); the port is not compared. 0 on
    /// every other path.
    pub source_rejected: u64,
}
