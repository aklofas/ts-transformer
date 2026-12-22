//! `RtspClient::setup` (explicit media) + `setup_mp2t_auto` (picks the
//! unique PT=33 m-line) + `setup_h264_auto` (picks the unique H.264
//! rtpmap m-line). Implements UDP-first attempt with 461 →
//! TCP-interleaved auto-fallback per RFC 7826 §17.4.6.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tst_core::cancel::FlagCancel;
use tst_core::net::dial::names_one_host;
use tst_core::net::udp_socket::bind_udp_socket_multicast_group;
use tst_core::transport::EndReason;

use crate::error::RtspError;
use crate::h264::depacketizer::H264DepayConfig;
use crate::rtcp::reception::Reception;
use crate::rtcp::stats::RtcpStats;
use crate::rtsp::client::builder::RtspMediaSource;
use crate::rtsp::client::driver::{Command, DATA_QUEUE_BOUND, RouteSpec, RtcpSink, UdpRtcpSpec};
use crate::rtsp::client::engine::{MAX_ROUTES, RequestSpec, RouteId, RouteKind, SetupRoute};
use crate::rtsp::client::session::{RtspSession, UdpSourcePin};
use crate::rtsp::client::{CLOSE_TEARDOWN_BOUND, RtspClient};
use crate::rtsp::message::{RtspMethod, RtspResponse};
use crate::rtsp::transport_negotiation::{
    PortChoice, ReplySource, bind_rtp_rtcp_pair, build_transport_request, parse_setup_reply,
};
use crate::sdp::pick::{pick_h264, pick_mp2t};
use crate::sdp::{Sdp, SdpMedia};
use crate::transport::{SourcePins, TakenSsrc};
use crate::url::RtspTransportPref;

/// Longest a SETUP waits after its reply for a host name `source=` to
/// resolve, when the request's own deadline is not sooner.
const SOURCE_RESOLVE_BOUND: Duration = Duration::from_secs(5);

/// Longest that wait goes without looking at the client's cancel.
const SOURCE_RESOLVE_SLICE: Duration = Duration::from_millis(100);

const SOURCE_HOST_UNRESOLVED: &str =
    "SETUP reply source= host did not resolve to an address of the control connection's family";

/// Most of a host name `source=` a log line shows: it is the server's text.
const SOURCE_HOST_SHOWN: usize = 64;

impl RtspClient {
    /// Setup the unique MP2T (PT=33) media line in `sdp`.
    ///
    /// # Errors
    ///
    /// - [`RtspError::NoMp2tMedia`] / [`RtspError::MultipleMp2tMedia`] if
    ///   the SDP does not contain exactly one PT=33 m-line.
    /// - Any error from [`Self::setup`].
    pub fn setup_mp2t_auto(&mut self, sdp: &Sdp) -> Result<RtspSession, RtspError> {
        let media = pick_mp2t(sdp)?;
        self.setup(media)
    }

    /// Setup the unique H.264 (RFC 6184) media line in `sdp`, returning a
    /// session and the negotiated [`H264DepayConfig`] ready for
    /// [`crate::rtsp::client::session::RtspSession::into_h264_receiver`].
    ///
    /// The returned tuple gives you everything you need to wire up the
    /// receiver: the session drives PLAY/PAUSE/TEARDOWN, and the config
    /// carries the negotiated payload type and any out-of-band SPS/PPS
    /// NALUs from `a=fmtp sprop-parameter-sets=`.
    ///
    /// # Errors
    ///
    /// - [`RtspError::NoH264Media`] / [`RtspError::MultipleH264Media`] if
    ///   the SDP does not contain exactly one H.264 rtpmap m-line.
    /// - [`RtspError::UnsupportedPacketizationMode`]`(2)` if the H.264
    ///   media advertises packetization-mode 2 (interleaved; not implemented).
    ///   Modes 0 and 1 proceed normally.
    /// - Any error from [`Self::setup`].
    pub fn setup_h264_auto(
        &mut self,
        sdp: &Sdp,
    ) -> Result<(RtspSession, H264DepayConfig), RtspError> {
        let h = pick_h264(sdp)?;
        if h.fmtp.packetization_mode == 2 {
            return Err(RtspError::UnsupportedPacketizationMode(2));
        }
        let session = self.setup(h.media)?;
        let config = H264DepayConfig {
            payload_type: h.payload_type,
            initial_parameter_sets: h.fmtp.sprop_parameter_sets,
            ..H264DepayConfig::default()
        };
        Ok((session, config))
    }

    /// Setup an explicit SDP media line.
    ///
    /// The SETUP goes to the media's control: an absolute `rtsp://` or
    /// `rtsps://` control (the scheme in any case) as it is; any other
    /// under the base of the last [`Self::describe`] answer (its
    /// `Content-Base`, else its `Content-Location`, else the request URL)
    /// with one `/` between them and nothing of the base taken away, so a
    /// query the base carries stays whole and the control lands behind it;
    /// `*` and no control are the base itself. A control that starts with
    /// `/` is appended under the base like any other.
    ///
    /// Tries UDP first when the URL's transport preference is `PreferUdp`
    /// or `ForceUdp`, falling back to TCP-interleaved on a 461 response
    /// only when the preference is `PreferUdp`. Any other 4xx/5xx
    /// surfaces immediately as [`RtspError::Protocol`].
    ///
    /// Over TCP-interleaved each media of the session gets its own channel
    /// pair, in SETUP order: the first asks for `interleaved=0-1`, the
    /// second `2-3`, up to four media; a fifth is refused before its SETUP
    /// is sent. A SETUP of a media already set up asks for its pair again,
    /// and the server's new reply replaces it. A TEARDOWN ends them all: the
    /// next session's media start again at `0-1`.
    ///
    /// A session that is over (the server expired it or ended it with a
    /// teardown notice or a `REDIRECT`, or the connection ended) is forgotten
    /// first, and the multicast groups it joined are left, as a TEARDOWN
    /// leaves them; this happens also when this SETUP then fails.
    ///
    /// # Errors
    ///
    /// - [`RtspError::UnsupportedTransport`] for a fifth media over
    ///   TCP-interleaved.
    /// - [`RtspError::Io`] on socket-level failure.
    /// - [`RtspError::Protocol`] on non-200 server response (after
    ///   exhausting auto-fallback).
    /// - [`RtspError::BadResponse`] on malformed SETUP response (missing
    ///   `Transport:` or `Session:` headers).
    pub fn setup(&mut self, media: &SdpMedia) -> Result<RtspSession, RtspError> {
        // Before anything of the new session is noted: a session that is
        // over is not the one this media joins.
        self.forget_ended_session();
        let pref = self.url.transport_preference;
        let setup_uri = self
            .controls
            .setup_uri(media.control.as_deref(), &self.url.render_no_credentials());

        // First attempt
        match self.attempt_setup(&setup_uri, pref) {
            Ok(session) => Ok(session),
            Err(RtspError::Protocol { code: 461, .. }) if pref == RtspTransportPref::PreferUdp => {
                // Auto-fallback to TCP-interleaved
                self.attempt_setup(&setup_uri, RtspTransportPref::ForceTcp)
            }
            Err(e) => Err(e),
        }
    }

    fn attempt_setup(
        &mut self,
        uri: &str,
        pref: RtspTransportPref,
    ) -> Result<RtspSession, RtspError> {
        // For UDP we need a local port pair before SETUP, in the control
        // connection's address family: the server sends to the address the
        // client connected from.
        let local_udp = if matches!(
            pref,
            RtspTransportPref::PreferUdp | RtspTransportPref::ForceUdp
        ) {
            let any = match self.peer_ip {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            };
            let choice = match self.udp_port_range {
                Some((lo, hi)) => PortChoice::Range { lo, hi },
                None => PortChoice::KernelPick { even: true },
            };
            match bind_rtp_rtcp_pair(any, choice) {
                Ok(pair) => Some(pair),
                Err(RtspError::Io(kind)) if pref == RtspTransportPref::PreferUdp => {
                    tracing::debug!(
                        target: "tst_rtp::rtsp::client",
                        ?kind,
                        "no local UDP port pair; setting up over TCP-interleaved"
                    );
                    return self.attempt_setup(uri, RtspTransportPref::ForceTcp);
                }
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let local_port = local_udp.as_ref().map(|(_, _, p)| *p).unwrap_or(0);
        // Each media its own route, numbered in SETUP order (RFC 2326
        // §10.12: a channel pair per stream); a client that holds no
        // session numbers anew.
        if self.session_id.is_none() {
            self.pull_routes.clear();
        }
        let route = self.pull_routes.route_of(uri);
        let media = route;
        if local_udp.is_none() && route >= MAX_ROUTES {
            return Err(RtspError::UnsupportedTransport);
        }
        // Past the fourth, only a UDP SETUP gets here: its reply installs
        // no route.
        let route = RouteId(u8::try_from(route).unwrap_or(u8::MAX));
        let transport_hdr = build_transport_request(pref, local_port, route.0)?;
        let held = self.session_id.clone();
        // The media's route. Its sinks go with the request, whichever
        // transport it asks for: the client's thread installs them when it
        // accepts an interleaved reply, so `$` frames a server sends right
        // behind that reply are not missed, and forgets them otherwise.
        let (data_tx, data_rx) = mpsc::sync_channel(DATA_QUEUE_BOUND);
        let rtcp_stats = Arc::new(Mutex::new(RtcpStats::default()));
        let ssrc = crate::transport::random_u32();
        let taken_ssrc = TakenSsrc::default();
        // SETUP authenticates like every method, hashing the digest against
        // the control URI. gortsplib/MediaMTX require auth on SETUP even
        // after an authenticated DESCRIBE.
        let deadline = self.request_deadline();
        let outcome = self.request_routed(
            RequestSpec {
                method: RtspMethod::Setup,
                uri: uri.to_string(),
                headers: vec![("transport", transport_hdr.clone())],
                body: None,
                announce_tracks: None,
                setup: Some(SetupRoute {
                    id: route,
                    kind: RouteKind::Pull,
                }),
            },
            Some(RouteSpec {
                id: route,
                inbound_media: Some(data_tx),
                inbound_rtcp: RtcpSink {
                    stats: rtcp_stats.clone(),
                    ssrc,
                    taken_ssrc: taken_ssrc.clone(),
                },
            }),
            deadline,
            None,
        )?;
        let resp = outcome.response;
        self.expect_ok(&resp)?;
        let sid = resp
            .session_id()
            .ok_or(RtspError::BadResponse {
                detail: "SETUP 200 missing Session: header",
            })?
            .to_string();
        // The client's thread learned the session from this reply too: its
        // pings carry the id and follow the advertised timeout.
        self.session_id = Some(sid.clone());

        // The transport the server's rewritten `Transport:` negotiated: the
        // client's thread read it, and installed the channel pair of an
        // interleaved one (the request asks for the media's pair; the
        // server may name another).
        let session = match outcome.setup {
            None if reply_is_multicast(&resp) => {
                let (_, rtcp, _port) = local_udp.ok_or(RtspError::BadResponse {
                    detail: "server replied UDP but we sent TCP-interleaved",
                })?;
                self.multicast_session(uri, held, sid, &resp, rtcp, deadline)?
            }
            None => {
                let (rtp, rtcp, _port) = local_udp.ok_or(RtspError::BadResponse {
                    detail: "server replied UDP but we sent TCP-interleaved",
                })?;
                // The reply's transport, or the request's when the reply
                // has none (the client's thread read it the same way).
                let reply_transport = resp
                    .headers
                    .get("transport")
                    .map_or(transport_hdr.as_str(), String::as_str);
                let pin = match self.media_pin(reply_transport, deadline) {
                    Ok(pin) => pin,
                    Err(e) => {
                        self.abandon_setup(uri, held);
                        return Err(e);
                    }
                };
                if let Some(pin) = &pin {
                    self.play_seqs.retain(|(_, seq)| seq.strong_count() > 0);
                    self.play_seqs
                        .push((uri.to_string(), Arc::downgrade(&pin.play_seq)));
                }
                // The client's thread reads the session's RTCP from the
                // media's sender, and sends its receiver reports to the
                // server's address (or the one the client named) at the
                // RTCP port the reply names, never to another address the
                // reply names; a thread that has ended does neither. Both
                // payloads a session can carry, MP2T (RFC 2250) and H.264
                // (RFC 6184), clock at 90 kHz.
                let reception = Reception::new(90_000, Instant::now());
                let report_ip = match self.media_source {
                    RtspMediaSource::Ip(ip) => ip,
                    _ => self.peer_ip,
                };
                let _ = self.driver.send(Command::UdpRtcp(UdpRtcpSpec {
                    media,
                    socket: rtcp,
                    rtcp: RtcpSink {
                        stats: rtcp_stats.clone(),
                        ssrc,
                        taken_ssrc: taken_ssrc.clone(),
                    },
                    pin: pin.as_ref().map(|pin| pin.pins),
                    reception: reception.published(),
                    report_to: parse_setup_reply(reply_transport)
                        .ok()
                        .and_then(|t| t.server_port)
                        .map(|(_, rtcp_port)| SocketAddr::new(report_ip, rtcp_port)),
                }));
                RtspSession::new_udp(
                    sid,
                    (rtp, None),
                    Some((rtcp_stats, ssrc, taken_ssrc)),
                    Some(reception),
                    self.url.recv_timeout,
                    self.current_life().media_slot(),
                    self.play_generation.clone(),
                    pin,
                )
            }
            Some(_) => RtspSession::new_interleaved(
                sid,
                data_rx,
                rtcp_stats,
                ssrc,
                taken_ssrc,
                self.url.recv_timeout,
                self.current_life().media_slot(),
                self.play_generation.clone(),
            ),
        };
        Ok(session)
    }

    /// The one address a UDP session takes media from (`None`: any), by
    /// the client's [`RtspMediaSource`]. `reply_transport` is the SETUP
    /// reply's transport, `request_deadline` the SETUP's. A host name
    /// `source=` that gives no address of the control connection's family
    /// by the request's deadline, or 5 s after the reply, adds nothing (see
    /// [`host_source_or_none`]). On a client given the addresses to dial it
    /// is not looked up and adds nothing.
    ///
    /// # Errors
    ///
    /// Of a host name `source=`: [`RtspError::LocalCancel`] once the cancel
    /// has fired while it resolves, [`RtspError::Io`] when its lookup
    /// cannot be started.
    fn media_pin(
        &self,
        reply_transport: &str,
        request_deadline: Option<Instant>,
    ) -> Result<Option<UdpSourcePin>, RtspError> {
        self.media_pin_with(reply_transport, request_deadline, |h| {
            Ok((h.as_str(), 0).to_socket_addrs()?.map(|a| a.ip()).collect())
        })
    }

    /// [`Self::media_pin`] with `lookup` as the name resolver.
    fn media_pin_with(
        &self,
        reply_transport: &str,
        request_deadline: Option<Instant>,
        lookup: impl FnOnce(String) -> std::io::Result<Vec<IpAddr>> + Send + 'static,
    ) -> Result<Option<UdpSourcePin>, RtspError> {
        let peer = self.peer_ip;
        let reply = match self.media_source {
            RtspMediaSource::Any => return Ok(None),
            // The caller names the sender: the reply's `ssrc=` describes
            // the server's own stream, which need not be that sender's.
            RtspMediaSource::Ip(ip) => {
                return Ok(Some(UdpSourcePin {
                    pins: SourcePins::one(ip),
                    ssrc: None,
                    play_seq: Arc::default(),
                    start_play: self.play_generation.load(Ordering::Acquire),
                    group: false,
                }));
            }
            RtspMediaSource::SetupReply => parse_setup_reply(reply_transport).ok(),
        };
        let (source, ssrc) = reply.map_or((None, None), |t| (t.source, t.ssrc));
        // The address the reply names AND the control connection's peer:
        // both are the server's as far as this side can know (a server
        // behind a translated address names its own private one).
        let named = match source {
            None => None,
            // A datagram of the other family cannot reach the session's
            // sockets (they are bound in the control connection's).
            Some(ReplySource::Ip(ip)) if ip.is_ipv4() != peer.is_ipv4() => {
                tracing::debug!(
                    target: "tst_rtp::rtsp::client",
                    %ip,
                    "SETUP reply source= is of the other address family; taking media from the server's address"
                );
                None
            }
            Some(ReplySource::Ip(ip)) => Some(ip),
            // The caller checked the address it gave; one the server's text
            // leads to would be unchecked.
            Some(ReplySource::Host(host)) if self.dials_given_addrs => {
                tracing::debug!(
                    target: "tst_rtp::rtsp::client",
                    host = ?shown_host(&host),
                    "SETUP reply source= is a host name, not resolved by a client given its addresses; taking media from the server's address"
                );
                None
            }
            Some(ReplySource::Host(host)) => {
                let bound = Instant::now() + SOURCE_RESOLVE_BOUND;
                let until = request_deadline.map_or(bound, |d| d.min(bound));
                let resolved = resolve_source(host.clone(), peer, until, &self.cancel, lookup);
                host_source_or_none(&host, resolved)?
            }
        };
        let pins = named.map_or(SourcePins::one(peer), |ip| SourcePins::two(peer, ip));
        Ok(Some(UdpSourcePin {
            pins,
            ssrc,
            play_seq: Arc::default(),
            start_play: self.play_generation.load(Ordering::Acquire),
            group: false,
        }))
    }

    /// A SETUP whose reply the client's thread took fails after all: the
    /// client goes back to the session it `held` before, and a session the
    /// reply made is torn down as a refused reply's is: one TEARDOWN to the
    /// SETUP's `uri`, whose answer nobody waits for. Its bytes are waited
    /// for, at most as long as a dropped client waits for its own
    /// TEARDOWN's: a caller that drops the client on this SETUP's error
    /// stops the client's thread, which takes no queued request after that.
    fn abandon_setup(&mut self, uri: &str, held: Option<String>) {
        let made = std::mem::replace(&mut self.session_id, held);
        let Some(sid) = made.filter(|sid| self.session_id.as_ref() != Some(sid)) else {
            return;
        };
        // As a TEARDOWN on a cancelled client: the reason goes first.
        if self.cancel.is_cancelled() {
            self.current_life().record(EndReason::Cancelled);
        }
        let (progress, written) = mpsc::channel();
        let queued = self.driver.send(Command::Request {
            spec: RequestSpec {
                method: RtspMethod::Teardown,
                uri: uri.to_string(),
                headers: vec![("session", sid)],
                body: None,
                announce_tracks: None,
                setup: None,
            },
            route: None,
            reply_deadline: Instant::now().checked_add(CLOSE_TEARDOWN_BOUND),
            progress,
        });
        // The first progress is `Written`, or `Done` for a request that
        // ended before its write.
        if queued.is_ok() {
            let _ = written.recv_timeout(CLOSE_TEARDOWN_BOUND);
        }
    }

    /// The session of a SETUP whose reply moves the media to a multicast
    /// group (RFC 2326 §12.39): its RTP is read from a socket joined to the
    /// group the reply names, from the senders and with the one SSRC a
    /// unicast UDP session takes. A reply that names no group this side can
    /// join is refused, and the session it made torn down. The session
    /// keeps the RTCP socket bound for its request, to which nothing is
    /// sent: it reads no report of the group's and sends none. A client
    /// given the addresses to dial joins no group a server names.
    ///
    /// # Errors
    ///
    /// [`RtspError::UnsupportedTransport`] on a client given the addresses
    /// to dial, and for a `destination=` that is not a multicast address of
    /// the control connection's family, or no `port=`; [`RtspError::Io`]
    /// when the group cannot be joined; those of
    /// [`Self::media_pin`].
    fn multicast_session(
        &mut self,
        uri: &str,
        held: Option<String>,
        sid: String,
        resp: &RtspResponse,
        rtcp: UdpSocket,
        deadline: Option<Instant>,
    ) -> Result<RtspSession, RtspError> {
        if self.dials_given_addrs {
            self.abandon_setup(uri, held);
            return Err(RtspError::UnsupportedTransport);
        }
        let reply_transport = resp.headers.get("transport").map_or("", String::as_str);
        let session = self
            .join_reply_group(reply_transport)
            .and_then(|(rtp, member)| {
                let pin = self.media_pin(reply_transport, deadline)?;
                Ok((rtp, member, pin))
            });
        let (rtp, member, mut pin) = match session {
            Ok(session) => session,
            Err(e) => {
                self.abandon_setup(uri, held);
                return Err(e);
            }
        };
        // A client's PLAY does not start a group's stream: the `seq=` of a
        // PLAY reply names no packet of it (RFC 7826 §18.45: the first packet
        // that results from the request), so every PLAY's reply reads as
        // naming none; and the stream that flows before the first PLAY is
        // no earlier session's but the group's, this session's own.
        if let Some(pin) = &mut pin {
            pin.play_seq.publish(u64::MAX, None);
            pin.group = true;
        }
        self.multicast_groups.0.push(member);
        Ok(RtspSession::new_udp(
            sid,
            (rtp, Some(rtcp)),
            None,
            None,
            self.url.recv_timeout,
            self.current_life().media_slot(),
            self.play_generation.clone(),
            pin,
        ))
    }

    /// A socket joined to the group a multicast SETUP reply names
    /// (`destination=` and the first port of `port=`), on the interface of
    /// the control connection's local address, and the membership TEARDOWN
    /// leaves.
    fn join_reply_group(
        &self,
        reply_transport: &str,
    ) -> Result<(UdpSocket, Membership), RtspError> {
        let reply = parse_setup_reply(reply_transport)?;
        let (group, port) = match (reply.destination, reply.port) {
            (Some(group), Some((port, _)))
                if group.is_multicast()
                    && group.is_ipv4() == self.peer_ip.is_ipv4()
                    && port != 0 =>
            {
                (group, port)
            }
            _ => return Err(RtspError::UnsupportedTransport),
        };
        let iface = match self.local_ip {
            Some(IpAddr::V4(ip)) if group.is_ipv4() => ip,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let named = (!iface.is_unspecified()).then(|| iface.to_string());
        let rtp = bind_udp_socket_multicast_group(group, port, named.as_deref())
            .map_err(|e| RtspError::Io(e.kind()))?;
        let socket = rtp.try_clone().map_err(|e| RtspError::Io(e.kind()))?;
        Ok((
            rtp,
            Membership {
                socket,
                group,
                iface,
            },
        ))
    }
}

/// Whether a SETUP reply moves the media to a multicast group.
fn reply_is_multicast(resp: &RtspResponse) -> bool {
    resp.headers
        .get("transport")
        .and_then(|t| parse_setup_reply(t).ok())
        .is_some_and(|t| t.multicast)
}

/// A group a session joined, on a handle of the socket that joined it.
struct Membership {
    socket: UdpSocket,
    group: IpAddr,
    /// The interface an IPv4 group was joined on.
    iface: Ipv4Addr,
}

impl Membership {
    fn leave(&self) {
        // Leaving fails only for a group the socket is no longer in.
        let _ = match self.group {
            IpAddr::V4(group) => self.socket.leave_multicast_v4(&group, &self.iface),
            IpAddr::V6(group) => self.socket.leave_multicast_v6(&group, 0),
        };
    }
}

/// The multicast groups this client's sessions joined. TEARDOWN leaves
/// them, and so does dropping the client: a receiver that outlives its
/// session then gets none of the group's datagrams.
#[derive(Default)]
pub(crate) struct GroupMemberships(Vec<Membership>);

impl GroupMemberships {
    /// Leave every group: the sessions that joined them are over.
    pub(crate) fn leave_all(&mut self) {
        for member in self.0.drain(..) {
            member.leave();
        }
    }
}

impl Drop for GroupMemberships {
    fn drop(&mut self) {
        self.leave_all();
    }
}

impl std::fmt::Debug for GroupMemberships {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("GroupMemberships")
            .field(&self.0.len())
            .finish()
    }
}

/// What a host name `source=` adds to a session's pin, given how it
/// `resolved`: its address; or nothing when it gave none in time, with one
/// `warn` (the session then takes media from the server's address alone).
///
/// # Errors
///
/// A cancel, or a lookup that could not be started: the SETUP fails.
fn host_source_or_none(
    host: &str,
    resolved: Result<IpAddr, RtspError>,
) -> Result<Option<IpAddr>, RtspError> {
    match resolved {
        Ok(ip) => Ok(Some(ip)),
        Err(e @ (RtspError::BadResponse { .. } | RtspError::Timeout)) => {
            // The name is the server's text: debug-escaped, and cut.
            tracing::warn!(
                target: "tst_rtp::rtsp::client",
                host = ?shown_host(host),
                error = %e,
                "SETUP reply source= host gave no address; taking media from the server's address alone"
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// At most the first 64 bytes of `host`, cut at a character boundary.
fn shown_host(host: &str) -> &str {
    &host[..host.floor_char_boundary(SOURCE_HOST_SHOWN)]
}

/// The first address `host` resolves to that names a sender in `peer`'s
/// family (canonical), resolved by `resolver` on a helper thread and
/// waited for until `until`, looking at `cancel` at least every 100 ms.
/// The helper thread outlives a wait that ends first, until `resolver`
/// returns (a system lookup cannot be cancelled).
///
/// # Errors
///
/// [`RtspError::BadResponse`] when it resolves to no such address or not
/// at all, [`RtspError::Timeout`] when it has not resolved by `until`,
/// [`RtspError::LocalCancel`] once `cancel` has fired.
fn resolve_source<R>(
    host: String,
    peer: IpAddr,
    until: Instant,
    cancel: &FlagCancel,
    resolver: R,
) -> Result<IpAddr, RtspError>
where
    R: FnOnce(String) -> std::io::Result<Vec<IpAddr>> + Send + 'static,
{
    let unresolved = RtspError::BadResponse {
        detail: SOURCE_HOST_UNRESOLVED,
    };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("tst-rtp-resolve".into())
        .spawn(move || {
            let _ = tx.send(resolver(host));
        })
        .map_err(|e| RtspError::Io(e.kind()))?;
    loop {
        if cancel.is_cancelled() {
            return Err(RtspError::LocalCancel);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RtspError::Timeout);
        }
        match rx.recv_timeout(left.min(SOURCE_RESOLVE_SLICE)) {
            Ok(Ok(addrs)) => {
                return addrs
                    .into_iter()
                    .map(|ip| ip.to_canonical())
                    .find(|ip| ip.is_ipv4() == peer.is_ipv4() && names_one_host(*ip))
                    .ok_or(unresolved);
            }
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => return Err(unresolved),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// The media of a pull, in SETUP order: the media whose SETUP URI is the
/// n-th distinct one of the session is set up on route n. Its `Debug` says
/// how many: the URIs carry the server's query.
#[derive(Default)]
pub(crate) struct PullRoutes(Vec<String>);

impl std::fmt::Debug for PullRoutes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PullRoutes").field(&self.0.len()).finish()
    }
}

impl PullRoutes {
    /// The route of the media set up at `uri`, numbered now when new.
    fn route_of(&mut self, uri: &str) -> usize {
        match self.0.iter().position(|u| u == uri) {
            Some(n) => n,
            None => {
                self.0.push(uri.to_owned());
                self.0.len() - 1
            }
        }
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use tst_core::transport::RecvTransport;
    use tst_test_helpers::timing::scaled;

    use crate::packet::{RTP_HEADER_LEN, RtpHeader};
    use crate::rtcp::{ReceiverReport, ReportBlock};
    use crate::rtsp::client::RtspClient;
    use crate::sdp::Sdp;

    const SDP: &[u8] = b"v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:trackID=0\r\n";

    /// Reads one request head from `sock`, or `None` when the client hung
    /// up first.
    fn request_head(sock: &mut TcpStream) -> Option<String> {
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            match sock.read(&mut chunk) {
                Ok(0) | Err(_) => return None,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
        Some(String::from_utf8_lossy(&head).into_owned())
    }

    /// Reads one request head from `sock`; its `CSeq`, or `None` when the
    /// client hung up first.
    fn request_cseq(sock: &mut TcpStream) -> Option<String> {
        request_head(sock).map(|head| cseq_of(&head))
    }

    fn cseq_of(head: &str) -> String {
        head.to_ascii_lowercase()
            .lines()
            .find_map(|l| l.strip_prefix("cseq:"))
            .map(str::trim)
            .unwrap_or("1")
            .to_owned()
    }

    /// A long session that sets one media up again and again holds no
    /// end-reason slot of a session value or receiver that is gone: after
    /// 1 000 SETUPs of the one media, each value dropped, the session's
    /// life holds the slot of the one still held and no other.
    #[test]
    fn a_media_set_up_again_and_again_leaves_no_slot_behind() {
        const SETUPS: usize = 1_000;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
            while let Some(cseq) = request_cseq(&mut sock) {
                sock.write_all(
                    format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: S1;timeout=60\r\n\
                         Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .unwrap();
            }
        });
        let mut client =
            RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/x?transport=tcp")).unwrap();
        let sdp = Sdp::parse(SDP).unwrap();
        let first = client.setup(&sdp.media[0]).unwrap().into_recv_transport();
        for n in 0..SETUPS {
            let session = client.setup(&sdp.media[0]);
            assert!(session.is_ok(), "SETUP {n}: {:?}", session.err());
        }
        let last = client.setup(&sdp.media[0]).unwrap();
        // The first receiver, still held, and the last session value.
        assert_eq!(client.current_life().media_slots(), 2);
        // Each still reads what ends the session.
        let last = last.into_recv_transport();
        client.teardown().unwrap();
        for held in [&first, &last] {
            assert_eq!(
                held.end_reason(),
                Some(tst_core::transport::EndReason::CleanTeardown)
            );
        }
        drop(client);
        peer.join().unwrap();
    }

    /// A receiver report on the interleaved RTCP channel whose block names
    /// the session's SSRC reaches the stats of the transport the session
    /// becomes: the client's thread matches against the SSRC the transport
    /// reports, and counts into the cell the transport reads.
    #[test]
    fn a_receiver_report_for_the_session_ssrc_reaches_the_transport() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ssrc_tx, ssrc_rx) = mpsc::channel::<u32>();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let Some(cseq) = request_cseq(&mut sock) else {
                return;
            };
            sock.write_all(
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: S1;timeout=60\r\n\
                     Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
            let Ok(ssrc) = ssrc_rx.recv_timeout(Duration::from_secs(10)) else {
                return;
            };
            let rr = ReceiverReport {
                ssrc: 0xDEAD_BEEF,
                report_blocks: vec![ReportBlock {
                    ssrc,
                    fraction_lost: 0,
                    cumulative_lost: 2024,
                    extended_highest_seq: 0,
                    jitter: 0,
                    last_sr: 0,
                    delay_since_last_sr: 0,
                }],
            }
            .encode()
            .unwrap();
            let mut frame = vec![b'$', 1];
            frame.extend_from_slice(&(rr.len() as u16).to_be_bytes());
            frame.extend_from_slice(&rr);
            sock.write_all(&frame).unwrap();
            // Hold the connection until the client hangs up.
            let _ = sock.read_to_end(&mut Vec::new());
        });

        let mut client =
            RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/x?transport=tcp")).unwrap();
        let sdp = Sdp::parse(SDP).unwrap();
        let session = client.setup_mp2t_auto(&sdp).unwrap();
        let ssrc = session.rtcp.as_ref().expect("an interleaved session").1;
        let transport = session.into_recv_transport();
        ssrc_tx.send(ssrc).unwrap();

        let give_up = Instant::now() + scaled(Duration::from_secs(5));
        loop {
            let lost = transport
                .socket_stats()
                .expect("a live transport reports stats")
                .packets_lost_send;
            if lost == 2024 {
                break;
            }
            assert!(
                Instant::now() < give_up,
                "the report for the session's SSRC never reached the transport (lost = {lost})"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        drop(transport);
        drop(client);
        peer.join().unwrap();
    }

    /// A server that names one interleaved channel for RTP and RTCP is
    /// played: the session is set up and a packet on that channel is
    /// received as RTP.
    #[test]
    fn a_setup_reply_naming_one_channel_twice_is_played_as_rtp() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ts = [0x47u8; 188];
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let Some(cseq) = request_cseq(&mut sock) else {
                return;
            };
            let mut out = format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: S1;timeout=60\r\n\
                 Transport: RTP/AVP/TCP;unicast;interleaved=3-3\r\n\r\n"
            )
            .into_bytes();
            let mut packet = [0u8; RTP_HEADER_LEN].to_vec();
            RtpHeader::new(7, 90_000, 0x1234_5678).encode_into(&mut packet);
            packet.extend_from_slice(&ts);
            out.extend_from_slice(&[b'$', 3]);
            out.extend_from_slice(&(packet.len() as u16).to_be_bytes());
            out.extend_from_slice(&packet);
            sock.write_all(&out).unwrap();
            // Hold the connection until the client hangs up.
            let _ = sock.read_to_end(&mut Vec::new());
        });

        let mut client = RtspClient::connect(&format!(
            "rtsp://127.0.0.1:{port}/x?transport=tcp&recv_timeout=10000"
        ))
        .unwrap();
        let sdp = Sdp::parse(SDP).unwrap();
        let session = client.setup_mp2t_auto(&sdp).unwrap();
        let mut transport = session.into_recv_transport();
        let mut buf = vec![0u8; transport.max_payload()];
        let n = transport.recv_bytes(&mut buf).unwrap();
        assert_eq!(&buf[..n], &ts[..]);

        drop(transport);
        drop(client);
        peer.join().unwrap();
    }

    // --- the address a UDP session takes media from ---

    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

    use tst_core::cancel::FlagCancel;

    use super::{host_source_or_none, resolve_source, shown_host};
    use crate::error::RtspError;
    use crate::rtsp::client::builder::RtspClientBuilder;
    use crate::transport::SourcePins;

    const V4_PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// Far enough that no row here reaches it.
    fn far() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    /// The first address in the control connection's family that can be
    /// a sender is taken, canonical.
    #[test]
    fn a_source_host_gives_its_first_address_of_the_control_family() {
        let cancel = FlagCancel::new();
        let got = resolve_source("cam".into(), V4_PEER, far(), &cancel, |_| {
            Ok(vec![
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                "::ffff:10.0.0.7".parse().unwrap(),
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8)),
            ])
        });
        assert_eq!(got.unwrap(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)));
        let v6_peer = IpAddr::V6(Ipv6Addr::LOCALHOST);
        let got = resolve_source("cam".into(), v6_peer, far(), &cancel, |_| {
            Ok(vec![V4_PEER, "fe80::1".parse().unwrap()])
        });
        assert_eq!(got.unwrap(), "fe80::1".parse::<IpAddr>().unwrap());
    }

    /// A name that gives no address to take media from is `BadResponse`
    /// (which the SETUP then ignores).
    #[test]
    fn a_source_host_that_does_not_resolve_is_bad_response() {
        let cancel = FlagCancel::new();
        let answers: [std::io::Result<Vec<IpAddr>>; 4] = [
            Err(std::io::Error::other("no such host")),
            Ok(Vec::new()),
            Ok(vec![IpAddr::V4(Ipv4Addr::UNSPECIFIED)]),
            Ok(vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]),
        ];
        for answer in answers {
            let shown = format!("{answer:?}");
            let got = resolve_source("cam".into(), V4_PEER, far(), &cancel, move |_| answer);
            assert!(
                matches!(got, Err(RtspError::BadResponse { .. })),
                "{shown}: {got:?}"
            );
        }
    }

    /// A name that gave no address in time adds nothing to the pin; a
    /// cancel, or a lookup that could not start, still fails the SETUP.
    #[test]
    fn only_a_cancel_or_a_failed_lookup_fails_a_setup_on_its_source_host() {
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
        assert_eq!(host_source_or_none("cam", Ok(ip)).unwrap(), Some(ip));
        let unresolved = RtspError::BadResponse {
            detail: super::SOURCE_HOST_UNRESOLVED,
        };
        assert_eq!(host_source_or_none("cam", Err(unresolved)).unwrap(), None);
        assert_eq!(
            host_source_or_none("cam", Err(RtspError::Timeout)).unwrap(),
            None
        );
        let got = host_source_or_none("cam", Err(RtspError::LocalCancel));
        assert!(matches!(got, Err(RtspError::LocalCancel)), "{got:?}");
        let got = host_source_or_none("cam", Err(RtspError::Io(std::io::ErrorKind::OutOfMemory)));
        assert!(matches!(got, Err(RtspError::Io(_))), "{got:?}");
    }

    /// A log line shows at most 64 bytes of the server's name, whole
    /// characters only.
    #[test]
    fn a_source_host_is_shown_cut_to_64_bytes() {
        assert_eq!(shown_host("media.invalid"), "media.invalid");
        let long = "é".repeat(40);
        let shown = shown_host(&long);
        assert_eq!(shown.len(), 64);
        assert!(long.starts_with(shown));
        let odd = format!("a{long}");
        assert_eq!(shown_host(&odd).len(), 63);
    }

    /// A resolution still running at the bound is the request's timeout,
    /// reported at the bound, not when the resolver returns.
    #[test]
    fn a_source_host_still_resolving_at_the_bound_is_a_timeout() {
        let (release, held) = mpsc::channel::<()>();
        let start = Instant::now();
        let got = resolve_source(
            "slow".into(),
            V4_PEER,
            start + Duration::from_millis(200),
            &FlagCancel::new(),
            move |_| {
                // Answers once the test is done with it, or after 3 s.
                let _ = held.recv_timeout(Duration::from_secs(3));
                Ok(vec![V4_PEER])
            },
        );
        let took = start.elapsed();
        drop(release);
        assert!(matches!(got, Err(RtspError::Timeout)), "{got:?}");
        assert!(took < scaled(Duration::from_secs(1)), "took {took:?}");
    }

    /// A cancel fired while the name resolves ends the wait as the cancel,
    /// long before the bound.
    #[test]
    fn a_cancel_ends_a_source_resolution() {
        let cancel = FlagCancel::new();
        let (started_tx, started) = mpsc::channel::<()>();
        let (release, held) = mpsc::channel::<()>();
        let canceller = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                if started.recv_timeout(Duration::from_secs(10)).is_ok() {
                    cancel.cancel();
                }
            })
        };
        let start = Instant::now();
        let got = resolve_source("slow".into(), V4_PEER, far(), &cancel, move |_| {
            let _ = started_tx.send(());
            let _ = held.recv_timeout(Duration::from_secs(10));
            Ok(vec![V4_PEER])
        });
        let took = start.elapsed();
        drop(release);
        canceller.join().unwrap();
        assert!(matches!(got, Err(RtspError::LocalCancel)), "{got:?}");
        assert!(took < scaled(Duration::from_secs(2)), "took {took:?}");
    }

    /// A pin written IPv4-mapped (as an IPv6 control connection can give
    /// it) is compared as the IPv4 address it maps.
    #[test]
    fn an_ipv4_mapped_peer_and_source_compare_as_ipv4() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        let mut transport = crate::transport::RtpRecvTransport::from_udp_socket(sock).unwrap();
        transport.set_source_pin(Some(SourcePins::one("::ffff:127.0.0.1".parse().unwrap())));
        transport.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
        let mut packet = [0u8; RTP_HEADER_LEN].to_vec();
        RtpHeader::new(1, 90_000, 0x0A0B_0C0D).encode_into(&mut packet);
        packet.extend_from_slice(&[0x47u8; 188]);
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(&packet, ("127.0.0.1", port))
            .unwrap();
        let mut buf = vec![0u8; transport.max_payload()];
        assert_eq!(transport.recv_bytes(&mut buf).unwrap(), 188);
        assert_eq!(transport.rtp_stats().source_rejected, 0);
    }

    // --- a client given the addresses to dial ---

    /// A client of a server at `127.0.0.1:port` under a name that never
    /// resolves, given the server's address to dial.
    fn client_given_the_address(port: u16) -> RtspClient {
        RtspClientBuilder::new(&format!("rtsp://camera.invalid:{port}/x?transport=udp"))
            .unwrap()
            .no_auto_keepalive(true)
            .connect_to(&[V4_PEER])
            .connect()
            .unwrap()
    }

    /// A host name `source=` is looked up by a client that resolved its
    /// server's name, never by one given the addresses to dial: that one
    /// takes media from the address it dialled. An address in `source=`
    /// adds that address to both.
    #[test]
    fn a_source_host_is_not_looked_up_by_a_client_given_its_addresses() {
        let named: IpAddr = "127.0.0.9".parse().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let resolving = RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/x")).unwrap();
        let given = client_given_the_address(port);
        for (client, lookups, pins) in [
            (&resolving, 1, SourcePins::two(V4_PEER, named)),
            (&given, 0, SourcePins::one(V4_PEER)),
        ] {
            let (looked_up, lookup) = mpsc::channel();
            let pin = client
                .media_pin_with(
                    "RTP/AVP;unicast;client_port=5000-5001;source=camera.invalid",
                    Some(far()),
                    move |host| {
                        looked_up.send(host).unwrap();
                        Ok(vec![named])
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(lookup.try_iter().count(), lookups);
            assert_eq!(pin.pins, pins);

            let pin = client
                .media_pin(
                    "RTP/AVP;unicast;client_port=5000-5001;source=127.0.0.9",
                    Some(far()),
                )
                .unwrap()
                .unwrap();
            assert_eq!(pin.pins, SourcePins::two(V4_PEER, named));
        }
    }

    /// A SETUP reply that moves the media to a multicast group is refused
    /// by a client given the addresses to dial: it joins nothing, and tears
    /// down the session the reply made.
    #[test]
    fn a_multicast_reply_is_refused_by_a_client_given_its_addresses() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, requests) = mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let Some(setup) = request_head(&mut sock) else {
                return;
            };
            let cseq = cseq_of(&setup);
            seen.send(setup).unwrap();
            sock.write_all(
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: MC1;timeout=60\r\n\
                     Transport: RTP/AVP;multicast;destination=239.55.99.1;\
                     port=55990-55991;ttl=1\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
            // The TEARDOWN is read, never answered.
            if let Some(teardown) = request_head(&mut sock) {
                seen.send(teardown).unwrap();
            }
        });
        let mut client = client_given_the_address(port);
        let sdp = Sdp::parse(SDP).unwrap();
        let r = client.setup(&sdp.media[0]);
        assert!(
            matches!(r, Err(RtspError::UnsupportedTransport)),
            "{:?}",
            r.err()
        );
        assert!(client.multicast_groups.0.is_empty());
        let next = || {
            requests
                .recv_timeout(scaled(Duration::from_secs(2)))
                .unwrap()
        };
        let setup = next();
        assert!(setup.starts_with("SETUP "), "{setup}");
        // The SETUP waited for the TEARDOWN's write, not for this read.
        let teardown = next();
        assert!(
            teardown.starts_with("TEARDOWN ") && teardown.contains("MC1"),
            "{teardown}"
        );
        drop(client);
        peer.join().unwrap();
    }

    // --- one SSRC at a time on a pinned UDP session ---

    /// A pinned session's transport on a fresh loopback socket, a sender
    /// (`send(ssrc, seq, tag)` sends one TS packet whose second byte is
    /// `tag`), the client's PLAY count and what the PLAY replies name; the
    /// session was set up at PLAY count 0 and the client has not played.
    #[allow(clippy::type_complexity)]
    fn latched_before_play(
        named: Option<u32>,
    ) -> (
        crate::transport::RtpRecvTransport,
        impl Fn(u32, u16, u8),
        std::sync::Arc<std::sync::atomic::AtomicU64>,
        std::sync::Arc<crate::transport::PlaySeq>,
    ) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        let mut transport = crate::transport::RtpRecvTransport::from_udp_socket(sock).unwrap();
        transport.set_source_pin(Some(SourcePins::one("127.0.0.1".parse().unwrap())));
        let play_seq = std::sync::Arc::new(crate::transport::PlaySeq::default());
        transport.latch_one_ssrc(named, play_seq.clone(), 0);
        let generation = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        transport.set_play_generation(generation.clone());
        transport.set_recv_timeout(Some(scaled(Duration::from_secs(5))));
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let send = move |ssrc: u32, seq: u16, tag: u8| {
            sender
                .send_to(&ts_packet(ssrc, seq, tag), ("127.0.0.1", port))
                .unwrap();
        };
        (transport, send, generation, play_seq)
    }

    /// [`latched_before_play`] after the client's first PLAY, whose reply
    /// named no `seq=`.
    #[allow(clippy::type_complexity)]
    fn latched(
        named: Option<u32>,
    ) -> (
        crate::transport::RtpRecvTransport,
        impl Fn(u32, u16, u8),
        std::sync::Arc<std::sync::atomic::AtomicU64>,
        std::sync::Arc<crate::transport::PlaySeq>,
    ) {
        let (transport, send, generation, play_seq) = latched_before_play(named);
        generation.store(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(1, None);
        (transport, send, generation, play_seq)
    }

    /// One RTP packet of SSRC `ssrc`, sequence number `seq`, carrying one
    /// TS packet whose second byte is `tag`.
    fn ts_packet(ssrc: u32, seq: u16, tag: u8) -> Vec<u8> {
        let mut packet = [0u8; RTP_HEADER_LEN].to_vec();
        RtpHeader::new(seq, 90_000, ssrc).encode_into(&mut packet);
        let mut ts = [0u8; 188];
        ts[0] = 0x47;
        ts[1] = tag;
        packet.extend_from_slice(&ts);
        packet
    }

    /// Nothing handed out by `transport` within `wait`.
    fn nothing_within(transport: &mut crate::transport::RtpRecvTransport, wait: Duration) {
        let mut buf = vec![0u8; transport.max_payload()];
        let got = transport.recv_timeout(&mut buf, wait);
        assert!(matches!(got, Ok(None)), "{got:?}");
    }

    /// The tag of the next TS packet `transport` hands out.
    fn next_tag(transport: &mut crate::transport::RtpRecvTransport) -> u8 {
        let mut buf = vec![0u8; transport.max_payload()];
        assert_eq!(transport.recv_bytes(&mut buf).unwrap(), 188);
        buf[1]
    }

    /// Pinned, the transport takes the first valid packet's SSRC and drops
    /// another's (RFC 3550 §3); a PLAY lets the next new one take over.
    #[test]
    fn a_pinned_udp_sessions_transport_takes_one_ssrc_and_the_play_switch() {
        let (mut t, send, generation, play_seq) = latched(None);
        send(1, 1, b'A');
        send(2, 1, b'B');
        send(1, 2, b'a');
        assert_eq!(next_tag(&mut t), b'A');
        assert_eq!(next_tag(&mut t), b'a');
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(2, Some(40));
        send(3, 40, b'C');
        assert_eq!(next_tag(&mut t), b'C');
    }

    /// The SSRC a SETUP reply named is the only one taken: neither a first
    /// packet of another, nor a PLAY's switch, nor its own silence lets
    /// another take the session.
    #[test]
    fn a_named_ssrc_is_the_only_one_taken() {
        let (mut t, send, generation, play_seq) = latched(Some(2));
        send(1, 1, b'X');
        send(2, 1, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(2, Some(2));
        send(3, 2, b'Y');
        send(2, 2, b'B');
        assert_eq!(next_tag(&mut t), b'B');
        // More than the second of quiet reading time after which an
        // unnamed latch would take another SSRC.
        let mut buf = vec![0u8; t.max_payload()];
        assert!(matches!(
            t.recv_timeout(&mut buf, Duration::from_millis(1200)),
            Ok(None)
        ));
        send(4, 3, b'Z');
        send(2, 3, b'C');
        assert_eq!(next_tag(&mut t), b'C');
        assert_eq!(t.rtp_stats().ssrc_rejected, 3);
    }

    /// On a UDP session the switch a PLAY arms is taken only by a packet in
    /// the window of the `seq=` that PLAY's reply named (RFC 2326 §12.33):
    /// another stream on the port (a stale session, a sender claiming the
    /// server's address) does not take it.
    #[test]
    fn a_play_switch_on_a_udp_session_is_taken_only_in_the_replys_window() {
        let (mut t, send, generation, play_seq) = latched(None);
        send(1, 10, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(2, Some(5000));
        send(2, 9000, b'X');
        send(2, 5000 + 256, b'Y');
        send(2, 5003, b'B');
        assert_eq!(next_tag(&mut t), b'B');
        send(1, 11, b'a');
        send(2, 5004, b'b');
        assert_eq!(next_tag(&mut t), b'b');
        assert_eq!(t.rtp_stats().ssrc_rejected, 3);
    }

    /// A PLAY reply that names no `seq=` arms no switch on a UDP session:
    /// another SSRC is taken only after the held one's quiet second.
    #[test]
    fn a_play_reply_without_seq_arms_no_switch_on_a_udp_session() {
        let (mut t, send, generation, play_seq) = latched(None);
        send(1, 10, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(2, None);
        send(2, 5000, b'X');
        send(1, 11, b'a');
        assert_eq!(next_tag(&mut t), b'a');
        let mut buf = vec![0u8; t.max_payload()];
        assert!(matches!(
            t.recv_timeout(&mut buf, Duration::from_millis(1200)),
            Ok(None)
        ));
        send(2, 5001, b'B');
        assert_eq!(next_tag(&mut t), b'B');
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
    }

    /// After a PLAY the first SSRC a UDP session takes is also the one in
    /// the reply's window: another stream that comes first takes nothing.
    #[test]
    fn the_first_ssrc_taken_after_a_play_on_a_udp_session_is_in_the_replys_window() {
        let (mut t, send, generation, play_seq) = latched_before_play(None);
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(1, Some(5000));
        send(2, 9000, b'X');
        send(3, 5000, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
    }

    /// A receive call whose deadline is near when the new stream's packet
    /// comes still waits for the PLAY's reply (as late past the deadline as
    /// a socket read notices it) and hands the packet out.
    ///
    /// The reply must be read inside that span, which a helper thread's
    /// sleep cannot promise on a loaded machine: a round whose reply came
    /// later, or whose receive call was past its deadline before it read
    /// the socket, proves nothing and is run again.
    #[test]
    fn a_short_receive_timeout_keeps_the_packet_that_waits_for_the_play_reply() {
        for _ in 0..10 {
            let (mut t, send, generation, play_seq) = latched(None);
            send(1, 10, b'A');
            assert_eq!(next_tag(&mut t), b'A');
            generation.fetch_add(1, std::sync::atomic::Ordering::Release);
            send(2, 7000, b'B');
            let publisher = {
                let play_seq = play_seq.clone();
                std::thread::spawn(move || {
                    // After the receive call's deadline, before a socket
                    // read would notice it.
                    std::thread::sleep(Duration::from_millis(30));
                    play_seq.publish(2, Some(7000));
                    Instant::now()
                })
            };
            let mut buf = vec![0u8; t.max_payload()];
            let called = Instant::now();
            let got = t.recv_timeout(&mut buf, Duration::from_millis(1));
            let published = publisher.join().unwrap();
            let rejected = t.rtp_stats().ssrc_rejected;
            // The wait ends one poll interval (100 ms) after the deadline.
            let reply_in_time = published.duration_since(called) < Duration::from_millis(90);
            let packet_was_read = rejected > 0 || matches!(got, Ok(Some(_)));
            if matches!(got, Ok(None)) && !(reply_in_time && packet_was_read) {
                continue;
            }
            assert!(
                matches!(got, Ok(Some(188))),
                "{got:?}, rejected {rejected}, the reply {:?} after the call",
                published.duration_since(called)
            );
            assert_eq!(buf[1], b'B');
            assert_eq!(rejected, 0);
            return;
        }
        panic!("no round in ten had the PLAY reply read inside the wait");
    }

    /// A new stream's packet that comes before the PLAY's reply has been
    /// read waits for it, and is then judged by its window.
    #[test]
    fn a_packet_that_comes_before_the_play_reply_waits_for_it() {
        let (mut t, send, generation, play_seq) = latched(None);
        send(1, 10, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        send(2, 7000, b'B');
        let publisher = {
            let play_seq = play_seq.clone();
            std::thread::spawn(move || {
                // Later than the receive call sees the packet, well within
                // the wait.
                std::thread::sleep(Duration::from_millis(50));
                play_seq.publish(2, Some(7000));
            })
        };
        assert_eq!(next_tag(&mut t), b'B');
        publisher.join().unwrap();
        assert_eq!(t.rtp_stats().ssrc_rejected, 0);
    }

    /// Before the client's first PLAY a UDP session takes nothing (RFC 2326:
    /// a server sends media after PLAY): a packet that comes then is
    /// dropped, counted in `ssrc_rejected` and takes no latch; after the
    /// PLAY the first valid packet is taken.
    #[test]
    fn a_udp_session_takes_nothing_before_the_first_play() {
        let (mut t, send, generation, play_seq) = latched_before_play(None);
        send(1, 1, b'X');
        nothing_within(&mut t, Duration::from_millis(200));
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(1, None);
        send(2, 1, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
    }

    /// The SSRC a SETUP reply named is not taken before the first PLAY
    /// either.
    #[test]
    fn a_named_ssrc_is_not_taken_before_the_first_play() {
        let (mut t, send, generation, play_seq) = latched_before_play(Some(2));
        send(2, 1, b'X');
        nothing_within(&mut t, Duration::from_millis(200));
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(1, None);
        send(2, 2, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        assert_eq!(t.rtp_stats().ssrc_rejected, 1);
    }

    /// A stream that was already sending before the first PLAY (an earlier
    /// session the server still sends to the port pair) does not take the
    /// session at that PLAY, also when its packets come first and the reply
    /// names no `seq=`: the stream that starts after the PLAY is taken.
    #[test]
    fn a_stream_that_came_before_the_first_play_does_not_take_the_session_at_it() {
        let (mut t, send, generation, play_seq) = latched_before_play(None);
        send(1, 1, b'X');
        nothing_within(&mut t, Duration::from_millis(200));
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        play_seq.publish(1, None);
        send(1, 2, b'X');
        send(2, 7, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        send(1, 3, b'X');
        send(2, 8, b'a');
        assert_eq!(next_tag(&mut t), b'a');
        assert_eq!(t.rtp_stats().ssrc_rejected, 3);
    }

    /// Sends one TS packet of SSRC 2, sequence number `seq`, from a fresh
    /// socket to `port`.
    fn send_to(port: u16, seq: u16, tag: u8) {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.send_to(&ts_packet(2, seq, tag), ("127.0.0.1", port))
            .unwrap();
    }

    /// The PLAY count raised (PLAY 2), packets of a new SSRC with
    /// sequence numbers `seqs` (all in the window of the reply's `seq=`
    /// 7000) sent at once, and the reply read about 600 ms later (longer
    /// than a packet waits for it), after which the stream sends one more
    /// packet (`B`). Returns the tag handed out first after the held
    /// stream's, and the packets refused.
    fn a_slow_play_reply_after(seqs: std::ops::RangeInclusive<u16>) -> (u8, u64) {
        let (mut t, send, generation, play_seq) = latched(None);
        send(1, 10, b'A');
        assert_eq!(next_tag(&mut t), b'A');
        let port = t.local_addr().unwrap().port();
        generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        let last = *seqs.end();
        for seq in seqs {
            send(2, seq, b'X');
        }
        let reply = {
            let play_seq = play_seq.clone();
            std::thread::spawn(move || {
                // The reply's lateness is the condition under test.
                std::thread::sleep(Duration::from_millis(600));
                play_seq.publish(2, Some(7000));
                send_to(port, last + 1, b'B');
            })
        };
        let first = next_tag(&mut t);
        reply.join().unwrap();
        (first, t.rtp_stats().ssrc_rejected)
    }

    /// A packet of another SSRC that comes before a slow PLAY reply is
    /// refused once its wait is over (it could be any stream); the new
    /// stream is taken from its first packet after the reply.
    #[test]
    fn a_packet_before_a_slow_play_reply_is_refused() {
        assert_eq!(a_slow_play_reply_after(7000..=7000), (b'B', 1));
    }

    /// Only the first packet before a slow PLAY reply waits for it: the
    /// ones after it are refused at once, so none of them is still waiting
    /// when the reply comes.
    #[test]
    fn only_the_first_packet_before_a_slow_play_reply_waits_for_it() {
        assert_eq!(a_slow_play_reply_after(7000..=7004), (b'B', 5));
    }

    /// The receiver-report address of a client's one UDP session whose
    /// SETUP reply carries `transport` (`None`: no `Transport` header), as
    /// the client's thread holds it, with the media's number.
    fn report_addresses(transport: Option<String>) -> Vec<(usize, Option<std::net::SocketAddr>)> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let Some(cseq) = request_cseq(&mut sock) else {
                return;
            };
            let transport = transport.map_or(String::new(), |t| format!("Transport: {t}\r\n"));
            sock.write_all(
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: S1;timeout=60\r\n{transport}\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
            // Hold the connection until the client hangs up.
            let _ = sock.read_to_end(&mut Vec::new());
        });
        let mut client =
            RtspClient::connect(&format!("rtsp://127.0.0.1:{port}/x?transport=udp")).unwrap();
        let _session = client.setup_mp2t_auto(&Sdp::parse(SDP).unwrap()).unwrap();
        // Behind the hand-over in the thread's command queue.
        let (state, addresses) = mpsc::channel();
        client
            .driver
            .send(crate::rtsp::client::driver::Command::UdpRtcpState(state))
            .unwrap();
        let addresses = addresses
            .recv_timeout(scaled(Duration::from_secs(5)))
            .unwrap();
        drop(client);
        peer.join().unwrap();
        addresses
    }

    /// A UDP session whose SETUP reply names no `server_port` has no
    /// address to send receiver reports to (a reply without a `Transport`
    /// header, or one without the key); with the key, the address is the
    /// server's (the control connection's peer) at the reply's second port.
    #[test]
    fn a_reply_without_a_server_port_gives_no_report_address() {
        assert_eq!(report_addresses(None), [(0, None)]);
        assert_eq!(
            report_addresses(Some("RTP/AVP;unicast;client_port=5000-5001".to_owned())),
            [(0, None)]
        );
        assert_eq!(
            report_addresses(Some(
                "RTP/AVP;unicast;client_port=5000-5001;server_port=6970-6971".to_owned()
            )),
            [(0, Some("127.0.0.1:6971".parse().unwrap()))]
        );
    }
}
