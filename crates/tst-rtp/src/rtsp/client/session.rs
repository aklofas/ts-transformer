//! `RtspSession` is the post-SETUP state held by `RtspClient::setup`'s
//! return value. Calling `into_recv_transport` converts it into a
//! `RtpRecvTransport` ready for `DemuxReceiver::new`.
//!
//! Two internal variants:
//!
//! - UDP-backed: holds the RTP socket bound at SETUP, and the RTCP
//!   statistics cell the client's thread counts the session's RTCP socket
//!   into (the thread holds that socket); a multicast session, whose RTCP
//!   nobody reads, holds its RTCP socket itself.
//! - TCP-interleaved-backed: holds the consumer side of the media queue
//!   the client's thread feeds from SETUP on, and the RTCP statistics
//!   cell that thread counts the interleaved RTCP channel into.

use std::net::UdpSocket;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use bytes::Bytes;

use crate::h264::depacketizer::H264DepayConfig;
use crate::h264::receiver::H264Receiver;
use crate::rtcp::reception::Reception;
use crate::rtcp::stats::RtcpStats;
use crate::rtsp::transport_negotiation::RtspTransportKind;
use crate::transport::{PlaySeq, RtpRecvTransport, SourcePins, TakenSsrc};
use tst_core::transport::EndReasonHandle;

/// State held between SETUP and PLAY / TEARDOWN.
///
/// # Send
///
/// This type is `Send`: moving it to a dedicated receive/watchdog thread
/// is a supported, documented use — a regression here is a breaking
/// change.
pub struct RtspSession {
    pub(crate) session_id: String,
    pub(crate) kind: RtspTransportKind,
    /// For UDP: the RTP socket bound at SETUP, and the RTCP socket when no
    /// thread reads it (a multicast session). `None` for TCP-interleaved.
    pub(crate) udp_sockets: Option<(UdpSocket, Option<UdpSocket>)>,
    /// For TcpInterleaved: consumer side of the media queue the client's
    /// thread feeds. `None` for UDP sessions.
    pub(crate) data_rx: Option<mpsc::Receiver<Bytes>>,
    /// The RTCP statistics cell the client's thread counts the session's
    /// RTCP into (the interleaved RTCP channel, or the UDP session's RTCP
    /// socket), the local SSRC it matches report blocks against, and the
    /// cell its sender-report anchor follows.
    /// [`Self::into_recv_transport`] hands all three to the transport.
    /// `None` for a multicast session.
    pub(crate) rtcp: Option<(Arc<Mutex<RtcpStats>>, u32, TakenSsrc)>,
    /// For UDP: the reception statistics the client's thread makes the
    /// session's receiver reports from, handed to the transport or receiver
    /// the session becomes, which counts each packet it hands out. `None`
    /// for TCP-interleaved and multicast sessions.
    pub(crate) reception: Option<Reception>,
    /// The `?recv_timeout=` value parsed from the `RtspUrl` at connect
    /// time (see `RtspClient::attempt_setup`). Applied to the transport
    /// / receiver built by [`Self::into_recv_transport`] /
    /// [`Self::into_h264_receiver`] via their `set_recv_timeout` setters
    /// — the session itself never blocks on I/O, so there is nothing to
    /// apply the deadline to before conversion.
    pub(crate) recv_timeout: Option<Duration>,
    /// Clone of the owning [`crate::rtsp::client::RtspClient`]'s
    /// [`EndReasonHandle`] — carried forward into
    /// [`Self::into_recv_transport`] / [`Self::into_h264_receiver`] so
    /// the resulting transport/receiver reports the SAME
    /// [`EndReason`](tst_core::transport::EndReason) the RTSP client's
    /// thread records, not a fresh (always-empty) slot.
    pub(crate) end_reason: EndReasonHandle,
    /// Clone of the owning client's PLAY count, handed to the MPEG-TS
    /// transport [`Self::into_recv_transport`] builds (see
    /// `RtpRecvTransport::set_play_generation`).
    pub(crate) play_generation: Arc<AtomicU64>,
    /// For UDP: where media is taken from (`None`: any sender, every
    /// SSRC), handed to the transport or receiver the session becomes.
    /// `None` for TCP-interleaved sessions.
    pub(crate) source_pin: Option<UdpSourcePin>,
}

/// Where a UDP session takes its media from: its server's addresses and,
/// from them, one SSRC at a time; `ssrc` is the one its SETUP reply named,
/// then the only one taken. `play_seq` is what each PLAY's reply names for
/// the session's stream (the client publishes it); `start_play` is the
/// client's PLAY count at the session's SETUP: until the count moves, the
/// client has not played the session and nothing is taken. `group`: the
/// session is a multicast group's, whose stream before the first PLAY is
/// its own.
#[derive(Debug, Clone)]
pub(crate) struct UdpSourcePin {
    pub(crate) pins: SourcePins,
    pub(crate) ssrc: Option<u32>,
    pub(crate) play_seq: Arc<PlaySeq>,
    pub(crate) start_play: u64,
    pub(crate) group: bool,
}

impl RtspSession {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_udp(
        sid: String,
        sockets: (UdpSocket, Option<UdpSocket>),
        rtcp: Option<(Arc<Mutex<RtcpStats>>, u32, TakenSsrc)>,
        reception: Option<Reception>,
        recv_timeout: Option<Duration>,
        end_reason: EndReasonHandle,
        play_generation: Arc<AtomicU64>,
        source_pin: Option<UdpSourcePin>,
    ) -> Self {
        Self {
            session_id: sid,
            kind: RtspTransportKind::Udp,
            udp_sockets: Some(sockets),
            data_rx: None,
            rtcp,
            reception,
            recv_timeout,
            end_reason,
            play_generation,
            source_pin,
        }
    }

    /// Construct a TCP-interleaved session from the media queue the
    /// client's thread feeds, the RTCP statistics cell it counts into, the
    /// SSRC it matches report blocks against and the cell its
    /// sender-report anchor follows.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_interleaved(
        sid: String,
        data_rx: mpsc::Receiver<Bytes>,
        rtcp_stats: Arc<Mutex<RtcpStats>>,
        ssrc: u32,
        taken_ssrc: TakenSsrc,
        recv_timeout: Option<Duration>,
        end_reason: EndReasonHandle,
        play_generation: Arc<AtomicU64>,
    ) -> Self {
        Self {
            session_id: sid,
            kind: RtspTransportKind::TcpInterleaved,
            udp_sockets: None,
            data_rx: Some(data_rx),
            rtcp: Some((rtcp_stats, ssrc, taken_ssrc)),
            reception: None,
            recv_timeout,
            end_reason,
            play_generation,
            source_pin: None,
        }
    }

    /// Session ID returned by the server at SETUP. Echoed back in PLAY /
    /// PAUSE / TEARDOWN under the `Session:` header.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Which transport flavor the server picked at SETUP.
    pub fn transport_kind(&self) -> RtspTransportKind {
        self.kind
    }

    /// Consume the session and return an `RtpRecvTransport` ready for
    /// `DemuxReceiver`.
    ///
    /// For UDP: wraps the SETUP-allocated RTP socket into a pre-built
    /// `RtpRecvTransport` (avoiding a second `listen()` call), which takes
    /// media only from the sender the session was set up with, one SSRC at
    /// a time (see [`crate::RtspMediaSource`]). On a unicast session
    /// `RtspClient`'s thread reads the session's RTCP socket, from the same
    /// sender, into the transport's statistics, and sends the server
    /// receiver reports about the packets the transport hands out.
    ///
    /// For TCP-interleaved: returns an `RtpRecvTransport` fed by the
    /// media queue `RtspClient`'s thread fills from SETUP on. That thread
    /// also counts the RR + SR frames arriving on the RTCP channel
    /// (RFC 7826 §14) into the transport's statistics, which
    /// `socket_stats().packets_lost_send` reports.
    pub fn into_recv_transport(mut self) -> RtpRecvTransport {
        let mut transport = match self.kind {
            RtspTransportKind::Udp => {
                let (rtp, _rtcp) = self.udp_sockets.expect("UDP session has sockets");
                let mut transport =
                    RtpRecvTransport::from_udp_socket(rtp).expect("from_udp_socket");
                transport.set_source_pin(self.source_pin.as_ref().map(|pin| pin.pins));
                if let Some(pin) = self.source_pin.take() {
                    transport.latch_one_ssrc(pin.ssrc, pin.play_seq, pin.start_play);
                    if pin.group {
                        transport.latch_a_groups_stream();
                    }
                }
                if let (Some((rtcp_stats, ssrc, taken_ssrc)), Some(reception)) =
                    (self.rtcp.take(), self.reception.take())
                {
                    transport.set_rtcp_cell(rtcp_stats, ssrc, taken_ssrc, reception);
                }
                transport
            }
            RtspTransportKind::TcpInterleaved => {
                let data_rx = self
                    .data_rx
                    .take()
                    .expect("TcpInterleaved session has a data_rx");
                let (rtcp_stats, ssrc, taken_ssrc) = self
                    .rtcp
                    .take()
                    .expect("TcpInterleaved session has an RTCP cell");
                RtpRecvTransport::from_interleaved(data_rx, rtcp_stats, ssrc, taken_ssrc)
            }
        };
        transport.set_recv_timeout(self.recv_timeout);
        transport.set_end_reason_slot(self.end_reason.clone());
        transport.set_play_generation(self.play_generation.clone());
        transport
    }

    /// Consume the session and return an [`H264Receiver`] wired to the
    /// transport negotiated at SETUP time.
    ///
    /// For UDP: takes the RTP socket bound at SETUP, and media only from
    /// the sender the session was set up with (see
    /// [`crate::RtspMediaSource`]). On a unicast session `RtspClient`'s
    /// thread reads the session's RTCP socket and sends the server receiver
    /// reports about the packets the receiver feeds to its depacketizer;
    /// the H.264 receiver reports no RTCP statistics.
    ///
    /// For TCP-interleaved: takes the media queue. The client's thread
    /// counts the RTCP channel itself; the H.264 receiver reports no RTCP
    /// statistics.
    ///
    /// Use the `config` returned by
    /// [`RtspClient::setup_h264_auto`](crate::rtsp::client::RtspClient::setup_h264_auto)
    /// to carry the negotiated payload type and out-of-band SPS/PPS NALUs
    /// into the receiver.
    ///
    /// # Call order
    ///
    /// The full sequence is `connect` → `describe` → `setup_h264_auto` →
    /// [`RtspClient::play`](crate::rtsp::client::RtspClient::play) →
    /// `into_h264_receiver`. Issue PLAY (on the still-live `RtspClient`)
    /// before converting the session: the server does not start pushing
    /// RTP data until it sees PLAY, so calling this first just leaves the
    /// returned [`H264Receiver::recv_au`] blocked waiting for AUs that
    /// never arrive until PLAY runs elsewhere. `RtspClient` and
    /// `RtspSession` are independent values — nothing here enforces the
    /// order at compile time or runtime, so this is a documented usage
    /// contract, not a checked one.
    pub fn into_h264_receiver(mut self, config: H264DepayConfig) -> H264Receiver {
        let mut receiver = match self.kind {
            RtspTransportKind::Udp => {
                let (rtp, _rtcp) = self.udp_sockets.expect("UDP session has sockets");
                let mut receiver =
                    H264Receiver::from_udp_socket_with(rtp, config).expect("from_udp_socket_with");
                receiver.set_source_pin(self.source_pin.as_ref().map(|pin| pin.pins));
                receiver.take_only_ssrc(self.source_pin.as_ref().and_then(|pin| pin.ssrc));
                if let Some(pin) = &self.source_pin {
                    receiver.take_media_after_play(self.play_generation.clone(), pin.start_play);
                }
                if let (Some((_, _, taken_ssrc)), Some(reception)) =
                    (self.rtcp.take(), self.reception.take())
                {
                    receiver.set_reception(reception, taken_ssrc);
                }
                receiver
            }
            RtspTransportKind::TcpInterleaved => {
                let data_rx = self
                    .data_rx
                    .take()
                    .expect("TcpInterleaved session has a data_rx");
                H264Receiver::from_mpsc(data_rx, config)
            }
        };
        receiver.set_recv_timeout(self.recv_timeout);
        receiver.set_end_reason_slot(self.end_reason.clone());
        receiver
    }
}
