use super::server_request::{Asked, ServerRequest};
use super::*;
use crate::packet::RtpHeader;
use crate::rtsp::framing::parse_binary_frame_header;
use crate::rtsp::message::RtspFraming;

impl ClientEngine {
    /// Bytes read from the control stream: interleaved `$` frames and RTSP
    /// messages, split at any byte. Ignored once the engine is closed (by
    /// `handle_closed` or a framing violation).
    pub(crate) fn handle_input(&mut self, bytes: &[u8], now: Instant) {
        if self.closed.is_some() {
            return;
        }
        self.inbuf.extend_from_slice(bytes);
        // Frames are consumed by offset and the buffer drained once, so a
        // read holding many small frames costs one copy, not one per frame.
        let mut at = 0;
        // Describes the first frame only, and only while it is incomplete:
        // whatever is consumed is followed by bytes framed from their own
        // start.
        let mut carried = self.front.take();
        while self.closed.is_none() {
            let rest = self.inbuf.get(at..).unwrap_or_default();
            if rest.is_empty() {
                break;
            }
            let used = if rest.first() == Some(&b'$') {
                let Some((channel, total_len)) = parse_binary_frame_header(rest) else {
                    break;
                };
                let payload = Bytes::copy_from_slice(rest.get(4..total_len).unwrap_or_default());
                self.route_frame(channel, payload);
                total_len
            } else {
                let mut scan = carried.take().unwrap_or_default();
                match scan.decide(rest) {
                    RtspFraming::NeedMore => {
                        self.front = Some(scan);
                        break;
                    }
                    RtspFraming::Complete { total_len } => {
                        let msg = rest.get(..total_len).unwrap_or_default();
                        match ServerRequest::parse(msg) {
                            Some(request) => self.handle_server_request(request),
                            None => {
                                let response_like = msg.starts_with(b"RTSP/");
                                let parsed = RtspResponse::parse(msg).map(|(resp, _)| resp);
                                self.route_message(parsed, response_like, now);
                            }
                        }
                        total_len
                    }
                    RtspFraming::NonUtf8Headers { skip } => {
                        self.counters.malformed_frames += 1;
                        if let Some(t) = self.caller.take() {
                            self.reply(
                                t.id,
                                Err(RtspError::BadResponse {
                                    detail: "non-UTF8 RTSP headers",
                                }),
                            );
                        }
                        skip
                    }
                    RtspFraming::HeadersTooLong => {
                        let msg = format!(
                            "control stream buffer exceeded RTSP header/body caps ({} bytes buffered)",
                            rest.len()
                        );
                        self.framing_violation("RTSP response headers exceed maximum", msg);
                        break;
                    }
                    RtspFraming::BadContentLength(detail) => {
                        let msg = format!("malformed RTSP Content-Length: {detail}");
                        self.framing_violation(detail, msg);
                        break;
                    }
                    RtspFraming::BodyOffsetOverflow => {
                        let detail = "RTSP body offset overflow";
                        self.framing_violation(detail, detail.to_string());
                        break;
                    }
                }
            };
            carried = None;
            at += used;
        }
        if self.closed.is_none() {
            self.inbuf.drain(..at.min(self.inbuf.len()));
        }
    }

    /// The control stream broke a framing rule it cannot be resynced past.
    fn framing_violation(&mut self, detail: &'static str, msg: String) {
        tracing::warn!(target: "tst_rtp::client::pump", %msg, "closing the control stream");
        self.counters.malformed_frames += 1;
        self.end_stream(
            io::ErrorKind::InvalidData,
            EndReason::ProtocolError { msg },
            true,
            RtspError::BadResponse { detail },
        );
    }

    /// One `$` frame: whole RTP packets on a route's RTP channel (their
    /// header is checked, not stripped), payloads on its RTCP channel.
    fn route_frame(&mut self, channel: u8, payload: Bytes) {
        let hit = (0u8..).zip(&self.routes).find_map(|(id, route)| {
            let route = (*route)?;
            (channel == route.rtp || channel == route.rtcp).then_some((RouteId(id), route))
        });
        match hit {
            Some((_, route)) if channel == route.rtp && route.kind == RouteKind::Push => {
                self.counters.rtp_frames += 1;
                self.events.push_back(Event::InboundDropped);
            }
            Some((id, route)) if channel == route.rtp => {
                self.counters.rtp_frames += 1;
                match RtpHeader::decode(&payload) {
                    Ok(_) => self.events.push_back(Event::Media {
                        route: id,
                        bytes: payload,
                    }),
                    Err(e) => {
                        self.counters.malformed_frames += 1;
                        tracing::debug!(
                            target: "tst_rtp::client::pump",
                            error = ?e,
                            "interleaved RTP frame rejected; counter ticked",
                        );
                    }
                }
            }
            Some((id, _)) => {
                self.counters.rtcp_frames += 1;
                self.events.push_back(Event::Rtcp {
                    route: id,
                    bytes: payload,
                });
            }
            None => {
                self.counters.malformed_frames += 1;
                tracing::debug!(
                    target: "tst_rtp::client::pump",
                    channel,
                    "frame on unknown channel; dropping"
                );
            }
        }
    }

    /// A request from the server. It never reaches the caller and takes no
    /// reply's place; its own reply goes out through the transmit queue,
    /// under the write-stall rule like every transmit, unless
    /// [`MAX_SERVER_REPLIES_UNWRITTEN`] are waiting already.
    ///
    /// A teardown notice or a `REDIRECT` ends the session, when it names
    /// this client's session or none (it is then the connection's). The
    /// end comes first: its reason is reported before the reply is queued,
    /// so nothing the server does next, closing or resetting the
    /// connection, can name another, and it does not depend on the reply.
    /// A redirect is not followed.
    fn handle_server_request(&mut self, request: ServerRequest) {
        self.counters.rtsp_messages += 1;
        let ours = request.session.is_none() || request.session == self.session_id;
        match &request.asked {
            Asked::Teardown if ours => self.end_session_for_server(EndReason::CleanTeardown),
            Asked::Redirect { location } if ours => {
                self.end_session_for_server(EndReason::Redirected {
                    location: location.clone(),
                });
            }
            _ => {}
        }
        if self.replies_unwritten >= MAX_SERVER_REPLIES_UNWRITTEN {
            self.counters.unmatched_replies += 1;
            tracing::debug!(
                target: "tst_rtp::client::pump",
                "a server request is not answered: too many replies are unwritten"
            );
            return;
        }
        self.replies_unwritten += 1;
        self.transmits.push_back(Transmit {
            bytes: request.reply(),
            txn: None,
            is_ping: false,
            is_reply: true,
        });
    }

    /// One complete RTSP message that is no request. A response that does
    /// not parse fails the waiting request with the parse error; anything
    /// else that is not a response answers nothing.
    fn route_message(
        &mut self,
        parsed: Result<RtspResponse, RtspError>,
        response_like: bool,
        now: Instant,
    ) {
        let resp = match parsed {
            Ok(resp) => resp,
            Err(e) => {
                self.counters.rtsp_messages += 1;
                match self.caller.take() {
                    Some(t) if response_like => self.reply(t.id, Err(e)),
                    other => {
                        self.caller = other;
                        self.counters.unmatched_replies += 1;
                    }
                }
                return;
            }
        };
        if !resp.cseq().is_some_and(|c| self.pings.contains(&c)) {
            self.counters.rtsp_messages += 1;
        }
        self.handle_reply(resp, now);
    }
}
