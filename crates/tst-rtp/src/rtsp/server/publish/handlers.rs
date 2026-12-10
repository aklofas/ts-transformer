//! ANNOUNCE / SETUP `mode=record` / RECORD request handlers for a
//! published mount.
//!
//! `handle_announce` is dispatched directly from `session.rs`'s
//! `dispatch`; `handle_setup_record` is reached only through
//! [`crate::rtsp::server::handlers::handle_setup`]'s `(MountEntry,
//! is_record)` routing (auth for the SETUP method is already checked
//! there, so this module's SETUP path does not re-check it); `handle_record`
//! is dispatched directly from `dispatch` too. TEARDOWN and PAUSE's
//! publisher arms live in `crate::rtsp::server::handlers` itself (they
//! only need one extra branch each, not a full handler).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use crate::rtsp::message::{RtspRequest, RtspResponse};
use crate::rtsp::server::handlers::{
    bind_server_udp_pair, error_response, generate_session_id, handle_not_valid_in_state,
};
use crate::rtsp::server::mount::MountEntry;
use crate::rtsp::server::path::{
    control_segment, extract_mount_path, last_path_segment, request_path,
};
use crate::rtsp::server::session::{Role, ServerSessionState};
use crate::rtsp::server::{ServerState, validate_mount_path};
use crate::rtsp::transport_negotiation::{RtspTransportKind, TransportResponse};
use crate::sdp::Sdp;

use super::PublishShape;
use super::adapter::{Mp2tAdapter, PublishAdapter};
use super::adapter_es::EsAdapter;
use super::mount::{PublishMountState, PublisherInfo};
use super::session::{PublishSession, TrackTransport};
use super::shape::{ShapeReject, TrackKind, classify_announce};

/// 200 OK with CSeq + Server headers, and a bare `Session: <id>` when
/// `session_id` is given. ANNOUNCE doesn't allocate a session id (the
/// first SETUP does, via `generate_session_id`), so its 200 passes
/// `None`; RECORD passes the session's existing id.
fn ok_response(req: &RtspRequest, session_id: Option<&str>) -> RtspResponse {
    let mut resp = crate::rtsp::server::handlers::ok_response(req);
    if let Some(id) = session_id {
        resp.headers.insert("session".into(), id.to_string());
    }
    resp
}

/// ANNOUNCE handler — RFC 2326 §10.3. Auth-gated.
///
/// Classifies the SDP body (`classify_announce`), claims the target
/// mount's publisher slot, builds the shape's `PublishAdapter`, and
/// installs a fresh `PublishSession` as the session's role.
///
/// Rejection codes:
/// - 401 Unauthorized — auth check fails.
/// - 455 Method Not Valid in This State — this session already has a
///   publisher (one ANNOUNCE per connection; TEARDOWN first to replace it),
///   or already holds reader state from a SETUP (one role per connection).
/// - 400 Bad Request — missing/non-`application/sdp` Content-Type, an
///   empty body, or a structurally unusable SDP (`ShapeReject::BadRequest`).
/// - 415 Unsupported Media Type — a well-formed SDP whose track
///   combination matches no accepted shape (`ShapeReject::Unsupported`).
/// - 404 Not Found — mount path not registered (and on-demand mounts
///   are off, or the path is not one a mount could be registered under).
/// - 503 Service Unavailable — on-demand mounts are on but the queue of
///   mounts the application has not taken yet is full, the table already
///   holds the cap of on-demand mounts; no mount is created.
/// - 503 — the server is stopping (any mount).
/// - 461 Unsupported Transport — the mount exists but is a local
///   (muxer-backed) mount, which never accepts a publisher.
/// - 403 Forbidden — the mount already has a publisher.
/// - 500 Internal Server Error — the elementary shape's muxer could not
///   be built. It is built before any mount is created or claimed, so
///   nothing was.
pub(crate) fn handle_announce(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    // One role per connection: no second publisher, and no publisher on
    // a connection that already set up (or is playing) as a reader.
    if !matches!(session.role, Role::Idle) {
        return handle_not_valid_in_state(req);
    }
    let ct = req
        .headers
        .get("content-type")
        .map(|s| s.to_ascii_lowercase());
    if ct.as_deref().map(|c| c.starts_with("application/sdp")) != Some(true) || req.body.is_empty()
    {
        return error_response(req, 400, "Bad Request");
    }
    let sdp = match Sdp::parse(&req.body) {
        Ok(s) => s,
        Err(_) => return error_response(req, 400, "Bad Request"),
    };
    let announced = match classify_announce(&sdp) {
        Ok(a) => a,
        Err(ShapeReject::BadRequest(detail)) => {
            tracing::debug!(
                target: "tst_rtp::server::publish",
                detail = ?detail,
                "ANNOUNCE rejected 400"
            );
            return error_response(req, 400, "Bad Request");
        }
        Err(ShapeReject::Unsupported(detail)) => {
            tracing::debug!(
                target: "tst_rtp::server::publish",
                detail = ?detail,
                "ANNOUNCE rejected 415"
            );
            return error_response(req, 415, "Unsupported Media Type");
        }
    };
    // Admission closes when `stop()` begins; the mounts' application
    // transports close only after its drain, so running publishers still
    // flush into them.
    if state.is_shut_down() {
        return error_response(req, 503, "Service Unavailable");
    }
    // The elementary shape's muxer is built before any mount is created or
    // claimed, so a refusal leaves the table and the queue as they were.
    let muxer = match announced.shape {
        PublishShape::Elementary { klv } => match EsAdapter::build_muxer(klv) {
            Ok(m) => Some(m),
            Err(e) => {
                tracing::error!(
                    target: "tst_rtp::server::publish",
                    error = %e,
                    "publish muxer construction failed"
                );
                return error_response(req, 500, "Internal Server Error");
            }
        },
        PublishShape::Mp2t => None,
    };
    let mount_path = extract_mount_path(&req.uri);
    let info = PublisherInfo {
        peer: session.peer_addr,
        shape: announced.shape,
        since: SystemTime::now(),
        generation: 0, // try_begin_publisher overwrites this with the mount's real value
    };
    let (mount, slot_generation) = {
        let mut mounts = match state.mounts.lock() {
            Ok(m) => m,
            Err(_) => return error_response(req, 500, "Internal Server Error"),
        };
        match mounts.get(&mount_path) {
            Some(MountEntry::Publish(m)) => {
                let m = m.clone();
                drop(mounts);
                let Some(generation) = m.try_begin_publisher(info) else {
                    return error_response(req, 403, "Forbidden");
                };
                // `stop()` may have begun since the check above: release the
                // claim so the mount is left as this ANNOUNCE found it.
                if state.is_shut_down() {
                    m.rollback_claim();
                    return error_response(req, 503, "Service Unavailable");
                }
                (m, generation)
            }
            Some(MountEntry::Local(_)) => {
                return error_response(req, 461, "Unsupported Transport");
            }
            None if state.builder.accept_unregistered_publishers
                && validate_mount_path(request_path(&req.uri)).is_ok() =>
            {
                match create_on_demand_mount(state, &mut mounts, &mount_path, info) {
                    Some(claimed) => claimed,
                    None => return error_response(req, 503, "Service Unavailable"),
                }
            }
            None => return error_response(req, 404, "Not Found"),
        }
    };
    let adapter: Box<dyn PublishAdapter> = match announced.shape {
        PublishShape::Mp2t => Box::new(Mp2tAdapter::new(
            mount.clone(),
            announced.tracks[0].payload_type,
        )),
        PublishShape::Elementary { klv } => {
            // `classify_announce` only yields `Elementary` with exactly one
            // H.264 track, plus exactly one KLV track when `klv` is set.
            let track = |kind| announced.tracks.iter().find(|t| t.kind == kind);
            let video = track(TrackKind::H264).expect("classified: one H.264 track");
            let klv_track = klv.then(|| track(TrackKind::Klv).expect("classified: one KLV track"));
            let muxer = muxer.expect("built above for the elementary shape");
            Box::new(EsAdapter::with_muxer(
                mount.clone(),
                video,
                klv_track,
                muxer,
            ))
        }
    };
    session.set_role(Role::Publisher(PublishSession::new(
        mount,
        slot_generation,
        announced,
        adapter,
    )));
    ok_response(req, None)
}

/// Create an on-demand publish mount at `path`, claim its publisher slot
/// for `info`, queue its handle for
/// [`crate::rtsp::server::RtspServer::next_publisher`], and only then insert
/// it into `mounts`, so a full (or closed) queue leaves no orphan mount
/// behind. The mount is queued already claimed, so a consumer that closes
/// it at once cannot refuse the announcing publisher. Returns the mount and
/// the claimed publisher generation, or `None` when the table already holds
/// [`crate::rtsp::server::ON_DEMAND_MOUNT_CAP`] on-demand mounts or the
/// queue refused it (the claim is then released).
///
/// The caller holds the `mounts` lock across the lookup that found no
/// entry and this insert, and `try_send` never blocks, so two ANNOUNCEs
/// racing on one new path cannot both create it: the second finds the
/// first's mount in the table and reuses it (its publisher slot then
/// decides 200 or 403).
fn create_on_demand_mount(
    state: &Arc<ServerState>,
    mounts: &mut HashMap<String, MountEntry>,
    path: &str,
    info: PublisherInfo,
) -> Option<(Arc<PublishMountState>, u64)> {
    let on_demand = mounts
        .values()
        .filter(|e| matches!(e, MountEntry::Publish(m) if m.on_demand))
        .count();
    if on_demand >= crate::rtsp::server::ON_DEMAND_MOUNT_CAP {
        tracing::debug!(
            target: "tst_rtp::server::publish",
            path,
            "on-demand mount refused: on-demand mount cap reached"
        );
        return None;
    }
    let m = PublishMountState::new_on_demand_with_exit(
        path,
        state.builder.fanout_capacity,
        state.builder.end_publish_mount_on_publisher_exit,
        state.publish_counters.clone(),
    );
    // A fresh mount's slot is open; `?` only guards the impossible case.
    let generation = m.try_begin_publisher(info)?;
    let queued = state
        .publish_queue_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|tx| tx.try_send(m.clone()).is_ok());
    if !queued {
        tracing::debug!(
            target: "tst_rtp::server::publish",
            path,
            "on-demand mount refused: queue full or server stopping"
        );
        m.rollback_claim();
        return None;
    }
    mounts.insert(path.to_string(), MountEntry::Publish(m.clone()));
    Some((m, generation))
}

/// SETUP (`mode=record`) handler — reached only via
/// [`crate::rtsp::server::handlers::handle_setup`]'s routing match, after
/// the session loop admitted the SETUP
/// ([`crate::rtsp::server::handlers::authorize_request`]) and the handler
/// resolved `mount_path`/`parsed` — this function does not repeat either.
///
/// Rejection codes:
/// - 455 Method Not Valid in This State — no ANNOUNCE has run on this
///   session yet, or the named track is already set up.
/// - 454 Session Not Found — the request carries a `Session:` header
///   that doesn't match the session id this publisher's first SETUP
///   already allocated (a later track's SETUP on the wrong connection).
/// - 404 Not Found — the SETUP URI's control segment doesn't name any
///   track this ANNOUNCE declared.
/// - 461 Unsupported Transport — no spec of the request's `Transport` can
///   be served (refused by `handle_setup` before this function runs, which
///   hands this function the spec it chose): a unicast UDP spec with no
///   `client_port=`, any transport other than TCP-interleaved on a server
///   that does not allow UDP media, a profile other than `RTP/AVP`, or
///   `multicast`.
/// - 500 Internal Server Error — UDP bind failure, no free interleaved
///   channel pair, or `local_addr` not yet set.
pub(crate) fn handle_setup_record(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
    parsed: &TransportResponse,
    mount_path: &str,
    routed_mount: &Arc<PublishMountState>,
) -> RtspResponse {
    let Some(publish) = session.publisher() else {
        return handle_not_valid_in_state(req);
    };
    // The caller (`handle_setup`) resolved `routed_mount` from the
    // request URI's path — ordinarily that's exactly this session's
    // announced mount, but `publisher_mount_path`'s announced-control
    // matching derives the mount path from the URI's trailing segment,
    // which a crafted or buggy request could point at a DIFFERENT
    // registered publish mount while still matching this session's own
    // announced control text. Never let a SETUP silently move this
    // session's publisher onto another mount.
    if !Arc::ptr_eq(routed_mount, &publish.mount) {
        return handle_not_valid_in_state(req);
    }
    // A later track's SETUP on this connection must name the session id
    // the first SETUP already allocated — the Session header is optional
    // on the first SETUP (no id exists yet) but must match once one does.
    if session.session_id().is_some()
        && crate::rtsp::server::handlers::names_another_session(req, session)
    {
        return error_response(req, 454, "Session Not Found");
    }
    // Resolve the track: first by an exact match against whatever the
    // SDP actually announced as `a=control` (handles any convention,
    // e.g. gst-rtsp-server's bare `stream=0`); if that finds nothing
    // (including when the announce had no `a=control` at all), fall
    // back to the fixed-prefix `control_segment` resolution, which also
    // covers the no-control, bare-mount-URI, single-track case the
    // exact match cannot (a track with no announced control never
    // matches an exact-text comparison).
    let idx = last_path_segment(&req.uri)
        .and_then(|seg| publish.track_for_raw_segment(seg))
        .or_else(|| {
            let segment = control_segment(&req.uri);
            session
                .publisher_mut()
                .expect("checked Some above")
                .track_for_control(segment)
        });
    let Some(idx) = idx else {
        return error_response(req, 404, "Not Found");
    };
    // A track is set up once. A second SETUP would orphan the first
    // transport (and, after RECORD, a UDP track's new sockets would never
    // get an ingest task).
    if session.publisher().expect("checked Some above").tracks[idx]
        .transport
        .is_some()
    {
        return handle_not_valid_in_state(req);
    }

    let (transport_response_header, track_transport) = match parsed.kind {
        RtspTransportKind::Udp => {
            // Nothing reaches this: `transport_refusal` refuses unicast UDP
            // without a `client_port` pair, a publisher's as a reader's, so
            // `handle_setup` hands over no such spec. It stays a `461`, not a
            // panic, should that change.
            let Some(client_port) = parsed.client_port else {
                return error_response(req, 461, "Unsupported Transport");
            };
            let local_ip = match *state.local_addr.lock().unwrap() {
                Some(addr) => addr.ip(),
                None => return error_response(req, 500, "Internal Server Error"),
            };
            let (rtp_sock, rtcp_sock, server_rtp_port) = match bind_server_udp_pair(local_ip) {
                Ok(t) => t,
                Err(_) => return error_response(req, 500, "Internal Server Error"),
            };
            // Same +1 companion-port guard as the reader path's UDP branch.
            let Some(server_rtcp_port) = server_rtp_port.checked_add(1) else {
                return error_response(req, 500, "Internal Server Error");
            };
            (
                format!(
                    "RTP/AVP;unicast;client_port={}-{};server_port={}-{};mode=record",
                    client_port.0, client_port.1, server_rtp_port, server_rtcp_port,
                ),
                TrackTransport::Udp {
                    rtp: rtp_sock,
                    rtcp: rtcp_sock,
                },
            )
        }
        RtspTransportKind::TcpInterleaved => {
            let Some((base, companion)) = session
                .publisher()
                .expect("checked Some above")
                .interleaved_pair_for(parsed.interleaved)
            else {
                return error_response(req, 500, "Internal Server Error");
            };
            (
                format!("RTP/AVP/TCP;unicast;interleaved={base}-{companion};mode=record"),
                TrackTransport::Interleaved {
                    rtp: base,
                    rtcp: companion,
                },
            )
        }
    };
    session.publisher_mut().expect("checked Some above").tracks[idx].transport =
        Some(track_transport);

    let session_id = match session.session_id() {
        Some(id) => id.to_owned(),
        None => generate_session_id(),
    };
    session.publisher_set_up(session_id.clone(), mount_path.to_string());

    let mut resp = ok_response(req, None);
    resp.headers.insert(
        "session".into(),
        format!(
            "{};timeout={}",
            session_id,
            state.builder.session_timeout.as_secs()
        ),
    );
    resp.headers
        .insert("transport".into(), transport_response_header);
    resp
}

/// RECORD handler — RFC 2326 §10.11. Auth-gated.
///
/// Spawns one UDP ingest task (`super::udp_ingest::spawn_udp_ingest`)
/// per `TrackTransport::Udp` track that doesn't already have one running —
/// gated per-track by `PublishTrack::udp_spawned`, so a later RECORD on
/// the same session (RFC 2326 §10.11 allows one) never spawns a
/// duplicate. Interleaved tracks spawn nothing; their RTP/RTCP already
/// arrives on the control connection and is dispatched by the session
/// loop's `$`-frame arm.
///
/// Rejection codes:
/// - 401 Unauthorized — auth check fails.
/// - 454 Session Not Found — refused in `dispatch` before this runs: the
///   `Session` header names another session.
/// - 455 Method Not Valid in This State — no publisher on this session,
///   its announced tracks aren't all SETUP yet, or the mount no longer
///   holds this session's publisher slot (removed or closed meanwhile).
/// - 503 Service Unavailable — the server is stopping.
pub(crate) fn handle_record(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    let peer_ip = session.peer_addr.ip();
    let Some(publish) = session.publisher_mut() else {
        return handle_not_valid_in_state(req);
    };
    if !publish.all_tracks_set_up() {
        return handle_not_valid_in_state(req);
    }
    // The mount released this session's publisher slot (`remove_mount` or
    // `stop()` closed it while the session was between SETUP and RECORD):
    // refuse rather than feed a mount nothing reads from.
    if !publish.mount.holds_publisher(publish.slot_generation) {
        return handle_not_valid_in_state(req);
    }
    // No recording starts once `stop()` has begun; the application
    // transports stay open until its drain ends, for the publishers
    // already recording. A repeated RECORD from a session that is already
    // recording is not a new start: an admitted publisher is never refused.
    if !publish.recording && state.is_shut_down() {
        return error_response(req, 503, "Service Unavailable");
    }
    publish.mark_recording();
    // A publisher may start a new source at a RECORD: every one answered
    // 200 lets each track take one switch to another SSRC at once.
    publish
        .adapter
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .on_record();
    for idx in 0..publish.tracks.len() {
        let track = &publish.tracks[idx];
        if track.udp_spawned {
            continue;
        }
        let Some(TrackTransport::Udp { rtp, rtcp }) = &track.transport else {
            continue;
        };
        let handle = super::udp_ingest::spawn_udp_ingest(
            idx,
            rtp.clone(),
            rtcp.clone(),
            peer_ip,
            track.announced.payload_type,
            publish.adapter.clone(),
            publish.adapter_ended.clone(),
            publish.mount.clone(),
            publish.last_media_ms.clone(),
            publish.udp_cancel.clone(),
        );
        publish.udp_tasks.push(handle);
        publish.tracks[idx].udp_spawned = true;
    }
    ok_response(req, session.session_id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp::message::{RtspMethod, RtspRequest};
    use crate::rtsp::server::session::ServerSessionState;
    use crate::rtsp::server::test_state;
    use crate::url::RtspVersion;
    use std::time::Duration;

    const SDP_MP2T: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:streamid=0\r\n";

    fn announce(uri: &str, body: &str) -> RtspRequest {
        let mut r = RtspRequest::new(RtspMethod::Announce, uri, RtspVersion::V1_0);
        r.headers.insert("cseq".into(), "2".into());
        r.headers
            .insert("content-type".into(), "application/sdp".into());
        r.body = bytes::Bytes::from(body.to_string());
        r
    }
    fn req(m: RtspMethod, uri: &str) -> RtspRequest {
        let mut r = RtspRequest::new(m, uri, RtspVersion::V1_0);
        r.headers.insert("cseq".into(), "3".into());
        r
    }
    fn state_with_publish_mount() -> (
        Arc<ServerState>,
        Arc<super::super::mount::PublishMountState>,
    ) {
        let st = test_state();
        let m = super::super::mount::PublishMountState::new("/pub", 8, Default::default());
        st.mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(m.clone()));
        (st, m)
    }

    #[test]
    fn announce_mp2t_enters_publisher_role() {
        let (st, m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        let r = handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        assert_eq!(r.status, 200);
        let p = s.publisher().unwrap();
        let shape = m.publisher.lock().unwrap().info.as_ref().unwrap().shape;
        assert_eq!(shape, PublishShape::Mp2t);
        assert_eq!(p.tracks.len(), 1);
        assert!(m.publisher.lock().unwrap().info.is_some());
    }

    #[test]
    fn rule_key_follows_the_role_and_direction_follows_the_method() {
        use crate::rtsp::server::handlers::rule_key_and_direction;
        use crate::rtsp::server::mount_rules::Direction;
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        let key = |r: &RtspRequest, s: &ServerSessionState| rule_key_and_direction(r, s);
        // Idle: the URI's path; SETUP and TEARDOWN read.
        assert_eq!(
            key(&req(RtspMethod::Setup, "rtsp://h/pub/trackID=0"), &s),
            ("/pub".to_string(), Direction::Read)
        );
        assert_eq!(
            key(&req(RtspMethod::Teardown, "rtsp://h/pub"), &s),
            ("/pub".to_string(), Direction::Read)
        );
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s).status,
            200
        );
        // Publisher: a SETUP whose control segment is not a known prefix
        // still keys on the ANNOUNCE's mount, before any SETUP recorded it.
        assert_eq!(s.mount_path(), None);
        assert_eq!(
            key(&req(RtspMethod::Setup, "rtsp://h/pub/video"), &s),
            ("/pub".to_string(), Direction::Publish)
        );
        assert_eq!(
            key(&req(RtspMethod::Teardown, "rtsp://h/pub"), &s),
            ("/pub".to_string(), Direction::Publish)
        );
        // Every role-keyed method takes the publisher's direction.
        for m in [RtspMethod::Pause, RtspMethod::Play, RtspMethod::Record] {
            assert_eq!(
                key(&req(m, "rtsp://h/pub"), &s),
                ("/pub".to_string(), Direction::Publish),
                "{m:?}"
            );
        }
        // ANNOUNCE keys on its URI and publishes.
        assert_eq!(
            key(&announce("rtsp://h/other", SDP_MP2T), &s),
            ("/other".to_string(), Direction::Publish)
        );
        // DESCRIBE names its own path whatever the role.
        assert_eq!(
            key(&req(RtspMethod::Describe, "rtsp://h/other"), &s),
            ("/other".to_string(), Direction::Read)
        );
    }

    #[test]
    fn a_readers_role_keyed_methods_all_read() {
        use crate::rtsp::server::handlers::rule_key_and_direction;
        use crate::rtsp::server::mount_rules::Direction;
        use crate::rtsp::server::session::{Playback, ReaderSession, ReaderTransport};
        let mut s = ServerSessionState::new();
        s.set_role(Role::Reader(ReaderSession {
            session_id: "1".into(),
            mount_path: "/live".into(),
            mount: crate::rtsp::server::mount::MountIdentity::none(),
            setup_uri: String::new(),
            transport: ReaderTransport::Multicast,
            playback: Playback::Ready,
            rtp: crate::rtsp::server::session::ReaderRtp::new(),
        }));
        for m in [
            RtspMethod::Play,
            RtspMethod::Pause,
            RtspMethod::Record,
            RtspMethod::Teardown,
        ] {
            assert_eq!(
                rule_key_and_direction(&req(m, "rtsp://h/elsewhere"), &s),
                ("/live".to_string(), Direction::Read),
                "{m:?}"
            );
        }
        // A SETUP may move the reader to another mount, so it keys on the
        // mount its URI names, still reading.
        assert_eq!(
            rule_key_and_direction(&req(RtspMethod::Setup, "rtsp://h/elsewhere/trackID=0"), &s),
            ("/elsewhere".to_string(), Direction::Read)
        );
        assert_eq!(
            rule_key_and_direction(&req(RtspMethod::Setup, "rtsp://h/live/trackID=1"), &s),
            ("/live".to_string(), Direction::Read)
        );
    }

    #[test]
    fn a_refused_record_ends_the_publisher_role() {
        use crate::rtsp::server::mount_rules::{MountPolicy, MountRule, RefuseStatus};
        let (st, m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s).status,
            200
        );
        st.mount_rules
            .set(
                "/pub",
                MountRule::new(
                    MountPolicy::Refuse(RefuseStatus::Forbidden),
                    MountPolicy::Inherit,
                ),
            )
            .unwrap();
        let r = crate::rtsp::server::session::dispatch(
            &req(RtspMethod::Record, "rtsp://h/pub"),
            &st,
            &mut s,
        );
        assert_eq!(r.status, 403);
        assert!(!r.headers.contains_key("www-authenticate"));
        assert!(matches!(s.role, Role::Idle));
        assert!(
            m.publisher.lock().unwrap().info.is_none(),
            "the slot is freed"
        );
    }

    #[test]
    fn announce_elementary_h264_klv_enters_publisher_role() {
        const SDP_ES: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:streamid=0\r\nm=application 0 RTP/AVP 97\r\na=rtpmap:97 smpte336m/90000\r\na=control:streamid=1\r\n";
        let (st, m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        let r = handle_announce(&announce("rtsp://h/pub", SDP_ES), &st, &mut s);
        assert_eq!(r.status, 200);
        let p = s.publisher().unwrap();
        let shape = m.publisher.lock().unwrap().info.as_ref().unwrap().shape;
        assert_eq!(shape, PublishShape::Elementary { klv: true });
        assert_eq!(p.tracks.len(), 2);
        assert!(m.publisher.lock().unwrap().info.is_some());
    }

    #[test]
    fn announce_refusals() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/nope", SDP_MP2T), &st, &mut s).status,
            404
        );
        let mut bad_ct = announce("rtsp://h/pub", SDP_MP2T);
        bad_ct
            .headers
            .insert("content-type".into(), "text/plain".into());
        assert_eq!(handle_announce(&bad_ct, &st, &mut s).status, 400);
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", ""), &st, &mut s).status,
            400
        );
        assert_eq!(
            handle_announce(
                &announce(
                    "rtsp://h/pub",
                    "v=0\r\no=- 0 0 IN IP4 1.2.3.4\r\ns=x\r\nt=0 0\r\nm=audio 0 RTP/AVP 97\r\na=rtpmap:97 L16/48000\r\na=control:a\r\n"
                ),
                &st,
                &mut s
            )
            .status,
            415
        );
        // reader (local) mount cannot be announced into
        let local = crate::rtsp::server::mount::MountState::new(
            "/live",
            crate::rtsp::server::mount::MountKind::Unicast,
            crate::rtsp::server::test_muxer_cfg(),
            8,
            st.ended(),
        )
        .unwrap();
        st.mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Local(local));
        assert_eq!(
            handle_announce(&announce("rtsp://h/live", SDP_MP2T), &st, &mut s).status,
            461
        );
    }

    #[test]
    fn second_publisher_on_a_live_mount_is_403() {
        let (st, _m) = state_with_publish_mount();
        let mut s1 = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s1).status,
            200
        );
        let mut s2 = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s2).status,
            403
        );
        assert!(s2.publisher().is_none());
        drop(s1); // publisher ends → mount idle
        let mut s3 = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s3).status,
            200
        );
    }

    #[test]
    fn setup_record_interleaved_then_record() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        let r = crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        assert_eq!(r.status, 200, "{:?}", r.headers);
        assert!(
            r.headers["transport"].contains("mode=record"),
            "{:?}",
            r.headers
        );
        assert!(r.headers["session"].contains(";timeout="));
        assert!(s.session_id().is_some());
        // The response header echoes the pair the session stored: an
        // even base and its companion.
        let (rtp, rtcp) = match s.publisher().unwrap().tracks[0].transport {
            Some(TrackTransport::Interleaved { rtp, rtcp }) => (rtp, rtcp),
            ref other => panic!("expected an Interleaved transport, got {other:?}"),
        };
        assert_eq!(rtcp, rtp + 1, "companion channel must be rtp+1");
        assert_eq!(rtp % 2, 0, "base channel must be even");
        assert!(
            r.headers["transport"].contains(&format!("interleaved={rtp}-{rtcp}")),
            "response Transport header must echo the stored pair: {:?}",
            r.headers
        );
        let mut rec = req(RtspMethod::Record, "rtsp://h/pub");
        rec.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        let r = handle_record(&rec, &st, &mut s);
        assert_eq!(r.status, 200);
        assert!(s.publisher().unwrap().recording);
    }

    #[test]
    fn record_after_the_mount_released_the_slot_is_455() {
        let (st, m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s).status,
            200
        );
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s).status,
            200
        );
        // What `RtspServer::remove_mount` does to a publish mount: out of
        // the table, then `close()`, which releases the publisher slot.
        st.mounts.lock().unwrap().remove("/pub");
        m.close();
        let mut rec = req(RtspMethod::Record, "rtsp://h/pub");
        rec.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        assert_eq!(handle_record(&rec, &st, &mut s).status, 455);
        assert!(!s.publisher().unwrap().recording);
    }

    #[test]
    fn announce_on_a_free_registered_mount_after_shutdown_is_503() {
        // `stop()`'s first step, before its Notice and drain: admission is
        // closed while the mounts' application transports stay open.
        let st = test_state();
        let m = super::super::mount::PublishMountState::new("/pub", 8, st.publish_counters.clone());
        st.mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(m.clone()));
        st.refuse_publish_work();
        let mut s = ServerSessionState::new();
        let r = handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        assert_eq!(r.status, 503);
        assert_eq!(
            st.publish_counters
                .active_publishers
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert!(m.publisher.lock().unwrap().info.is_none());
        assert!(s.publisher().is_none());
    }

    #[test]
    fn record_after_shutdown_is_refused() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s).status,
            200
        );
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s).status,
            200
        );
        st.refuse_publish_work();
        let mut rec = req(RtspMethod::Record, "rtsp://h/pub");
        rec.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        assert_eq!(handle_record(&rec, &st, &mut s).status, 503);
        assert!(!s.publisher().unwrap().recording);
    }

    #[test]
    fn during_stop_a_repeat_record_is_200_and_a_new_announce_is_503() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s).status,
            200
        );
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s).status,
            200
        );
        let mut rec = req(RtspMethod::Record, "rtsp://h/pub");
        rec.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        assert_eq!(handle_record(&rec, &st, &mut s).status, 200);
        assert!(s.publisher().unwrap().recording);
        st.refuse_publish_work();
        assert_eq!(
            handle_record(&rec, &st, &mut s).status,
            200,
            "a session already recording is not refused a repeat RECORD"
        );
        let mut fresh = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut fresh).status,
            503,
            "a new ANNOUNCE during stop is refused"
        );
    }

    #[test]
    fn record_racing_remove_mount_is_455_once_the_entry_is_gone() {
        // A publisher whose SETUP was answered before `remove_mount` took
        // the entry, and whose session's mount mirror the sessions snapshot
        // has not seen yet. Holding the `sessions` lock parks
        // `remove_mount` at that snapshot: by then the mount must already
        // be closed, so a RECORD arriving in the window is refused.
        let server = crate::rtsp::server::RtspServer::bind("rtsp://127.0.0.1:0").unwrap();
        let st = server.state.clone();
        let m = super::super::mount::PublishMountState::new("/pub", 8, st.publish_counters.clone());
        st.mounts
            .lock()
            .unwrap()
            .insert("/pub".into(), MountEntry::Publish(m.clone()));
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s).status,
            200
        );
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s).status,
            200
        );
        let mut rec = req(RtspMethod::Record, "rtsp://h/pub");
        rec.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        let sessions = st.sessions.lock().unwrap();
        std::thread::scope(|scope| {
            let remover = scope.spawn(|| server.remove_mount("/pub"));
            // Wait for the entry to leave the table and the slot to be
            // released; the deadline only bounds a failure.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while (st.mounts.lock().unwrap().contains_key("/pub")
                || m.publisher.lock().unwrap().info.is_some())
                && std::time::Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            let r = handle_record(&rec, &st, &mut s);
            let active = st
                .publish_counters
                .active_publishers
                .load(std::sync::atomic::Ordering::Relaxed);
            drop(sessions);
            remover.join().unwrap().unwrap();
            assert_eq!(r.status, 455, "RECORD after the entry left the table");
            assert!(!s.publisher().unwrap().recording);
            assert_eq!(active, 0);
        });
    }

    #[test]
    fn state_errors_455_461_454() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        // SETUP mode=record before ANNOUNCE
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s).status,
            455
        );
        // RECORD before SETUP
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        assert_eq!(
            handle_record(&req(RtspMethod::Record, "rtsp://h/pub"), &st, &mut s).status,
            455
        );
        // reader SETUP (no mode=record) on a publish mount
        let mut play_setup = req(RtspMethod::Setup, "rtsp://h/pub");
        play_setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        let mut reader = ServerSessionState::new();
        // readers ARE allowed on publish mounts — this must be 200 (fan-out path)
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&play_setup, &st, &mut reader).status,
            200
        );
        // mode=record SETUP by the publisher session with a wrong Session header
        let mut setup2 = setup.clone();
        setup2
            .headers
            .insert("session".into(), "deadbeefdeadbeef".into());
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s).status,
            200
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup2, &st, &mut s).status,
            454
        );
        // unknown control segment
        let mut setup3 = setup.clone();
        setup3.uri = "rtsp://h/pub/streamid=9".into();
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup3, &st, &mut s).status,
            404
        );
        // mode=record on a local mount
        let local = crate::rtsp::server::mount::MountState::new(
            "/live",
            crate::rtsp::server::mount::MountKind::Unicast,
            crate::rtsp::server::test_muxer_cfg(),
            8,
            st.ended(),
        )
        .unwrap();
        st.mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Local(local));
        let mut setup4 = setup.clone();
        setup4.uri = "rtsp://h/live".into();
        let mut s4 = ServerSessionState::new();
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&setup4, &st, &mut s4).status,
            461
        );
    }

    #[test]
    fn setup_record_on_a_different_mount_is_404() {
        let (st, _m) = state_with_publish_mount();
        let m2 = super::super::mount::PublishMountState::new("/pub2", 8, Default::default());
        st.mounts
            .lock()
            .unwrap()
            .insert("/pub2".into(), MountEntry::Publish(m2));
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        // "streamid=0" is this session's own announced control, so
        // `publisher_mount_path` resolves the mount path by stripping it
        // from the URI — landing on "/pub2", a DIFFERENT publish mount
        // than the one this session announced into. `handle_setup` must
        // answer as for a missing mount rather than move the publisher
        // there or reveal that the mount exists.
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub2/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        let r = crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        assert_eq!(r.status, 404);
        assert_eq!(s.mount_path(), None);
    }

    #[test]
    fn setup_record_resolves_gstreamer_stream_control() {
        // gst-rtsp-server's convention: `a=control:stream=0`, resolved
        // both by the generic `stream=` prefix now in `extract_mount_path`
        // / `control_segment`, and (for any OTHER control convention) by
        // `track_for_raw_segment`'s exact-match fallback.
        const SDP_STREAM_CONTROL: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:stream=0\r\n";
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_STREAM_CONTROL), &st, &mut s);
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/stream=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        let r = crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        assert_eq!(r.status, 200, "{:?}", r.headers);
        assert_eq!(s.mount_path(), Some("/pub"));
        assert!(matches!(
            s.publisher().unwrap().tracks[0].transport,
            Some(TrackTransport::Interleaved { .. })
        ));
    }

    #[test]
    fn teardown_ends_the_publisher_and_frees_the_mount() {
        let (st, m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let r = crate::rtsp::server::handlers::handle_teardown(
            &req(RtspMethod::Teardown, "rtsp://h/pub"),
            &st,
            &mut s,
        );
        assert_eq!(r.status, 200);
        assert!(s.publisher().is_none());
        assert!(m.publisher.lock().unwrap().info.is_none());
        assert_eq!(m.generation.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn pause_is_acknowledged_and_keeps_recording_state() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        handle_record(&req(RtspMethod::Record, "rtsp://h/pub"), &st, &mut s);
        let r = crate::rtsp::server::handlers::handle_pause(
            &req(RtspMethod::Pause, "rtsp://h/pub"),
            &st,
            &mut s,
        );
        assert_eq!(r.status, 200);
        assert!(s.publisher().is_some());
    }

    #[tokio::test]
    async fn setup_record_udp_binds_a_server_pair() {
        let (st, _m) = state_with_publish_mount();
        *st.local_addr.lock().unwrap() = Some("127.0.0.1:8554".parse().unwrap());
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/UDP;unicast;client_port=23348-23349;mode=record".into(),
        );
        let r = crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        assert_eq!(r.status, 200);
        let t = &r.headers["transport"];
        assert!(
            t.contains("server_port=")
                && t.contains("client_port=23348-23349")
                && t.contains("mode=record"),
            "{t}"
        );
        assert!(matches!(
            s.publisher().unwrap().tracks[0].transport,
            Some(TrackTransport::Udp { .. })
        ));
    }

    #[tokio::test]
    async fn record_spawns_one_udp_ingest_task_idempotently_and_teardown_ends_it() {
        let (st, _m) = state_with_publish_mount();
        *st.local_addr.lock().unwrap() = Some("127.0.0.1:8554".parse().unwrap());
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let mut setup = req(RtspMethod::Setup, "rtsp://h/pub/streamid=0");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/UDP;unicast;client_port=24350-24351;mode=record".into(),
        );
        let r = crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        assert_eq!(r.status, 200, "{:?}", r.headers);

        let mut rec = req(RtspMethod::Record, "rtsp://h/pub");
        rec.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        let r = handle_record(&rec, &st, &mut s);
        assert_eq!(r.status, 200);
        assert_eq!(s.publisher().unwrap().udp_tasks.len(), 1);

        // RFC 2326 §10.11 allows a later RECORD on the same session —
        // it must not spawn a second ingest task for the same track.
        let r2 = handle_record(&rec, &st, &mut s);
        assert_eq!(r2.status, 200);
        assert_eq!(s.publisher().unwrap().udp_tasks.len(), 1);

        // Take the handle out before TEARDOWN: `PublishSession::end`
        // cancels `udp_cancel` (which this held task observes through
        // its own `select!`) and then aborts anything still left in
        // `udp_tasks` as a backstop — pulling it out first means this
        // assertion is exercising the graceful cancel path, not the
        // abort backstop.
        let j = s.publisher_mut().unwrap().udp_tasks.pop().unwrap();

        let r3 = crate::rtsp::server::handlers::handle_teardown(
            &req(RtspMethod::Teardown, "rtsp://h/pub"),
            &st,
            &mut s,
        );
        assert_eq!(r3.status, 200);
        assert!(s.publisher().is_none());
        tokio::time::timeout(Duration::from_secs(2), j)
            .await
            .unwrap()
            .unwrap();
    }

    fn setup_record(uri: &str) -> RtspRequest {
        let mut setup = req(RtspMethod::Setup, uri);
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record".into(),
        );
        setup
    }

    #[test]
    fn setup_record_resolves_an_absolute_control_url_on_another_host() {
        const SDP_ABS: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:rtsp://example.invalid/pub/streamid=0\r\n";
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/pub", SDP_ABS), &st, &mut s).status,
            200
        );
        let r = crate::rtsp::server::handlers::handle_setup(
            &setup_record("rtsp://127.0.0.1/pub/streamid=0"),
            &st,
            &mut s,
        );
        assert_eq!(r.status, 200, "{:?}", r.headers);
        assert_eq!(s.mount_path(), Some("/pub"));
    }

    #[test]
    fn setup_record_resolves_an_absolute_control_url_naming_the_mount_itself() {
        // A single-track announce whose control is the aggregate URL: the
        // SETUP names the mount URI, which must not resolve to its parent.
        const SDP_ABS_MOUNT: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 33\r\na=control:RTSP://example.invalid:554/pub/\r\n";
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_ABS_MOUNT), &st, &mut s);
        let r = crate::rtsp::server::handlers::handle_setup(
            &setup_record("rtsp://127.0.0.1/pub"),
            &st,
            &mut s,
        );
        assert_eq!(r.status, 200, "{:?}", r.headers);
        assert_eq!(s.mount_path(), Some("/pub"));
    }

    #[test]
    fn reader_setup_on_a_publisher_session_is_455() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let mut reader_setup = req(RtspMethod::Setup, "rtsp://h/pub");
        reader_setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        let r = crate::rtsp::server::handlers::handle_setup(&reader_setup, &st, &mut s);
        assert_eq!(r.status, 455);
        assert!(
            matches!(s.role, Role::Publisher(_)),
            "still only a publisher"
        );
        assert_eq!(s.session_id(), None, "no reader session id minted");
    }

    #[test]
    fn play_on_a_publisher_session_is_455() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let r = crate::rtsp::server::handlers::handle_setup(
            &setup_record("rtsp://h/pub/streamid=0"),
            &st,
            &mut s,
        );
        assert_eq!(r.status, 200);
        let mut play = req(RtspMethod::Play, "rtsp://h/pub");
        play.headers
            .insert("session".into(), s.session_id().unwrap().to_owned());
        let r = crate::rtsp::server::handlers::handle_play(&play, &st, &mut s);
        assert_eq!(r.status, 455);
        assert!(!s.is_playing());
    }

    #[test]
    fn announce_on_a_reader_session_is_455() {
        let (st, m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        let mut reader_setup = req(RtspMethod::Setup, "rtsp://h/pub");
        reader_setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&reader_setup, &st, &mut s).status,
            200
        );
        let r = handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        assert_eq!(r.status, 455);
        assert!(s.publisher().is_none());
        assert!(
            m.publisher.lock().unwrap().info.is_none(),
            "slot not claimed"
        );
    }

    #[test]
    fn session_header_with_timeout_matches_and_a_set_up_track_is_not_set_up_twice() {
        let (st, _m) = state_with_publish_mount();
        let mut s = ServerSessionState::new();
        handle_announce(&announce("rtsp://h/pub", SDP_MP2T), &st, &mut s);
        let setup = setup_record("rtsp://h/pub/streamid=0");
        let r = crate::rtsp::server::handlers::handle_setup(&setup, &st, &mut s);
        assert_eq!(r.status, 200);
        let sid = s.session_id().unwrap().to_owned();

        // A Session header echoing `;timeout=60` names this session (not
        // 454); the track is already set up, so the second SETUP is 455.
        let mut again = setup.clone();
        again
            .headers
            .insert("session".into(), format!("{sid};timeout=60"));
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&again, &st, &mut s).status,
            455
        );
        // A different id with the same parameter is still 454.
        let mut wrong = setup.clone();
        wrong
            .headers
            .insert("session".into(), "deadbeefdeadbeef;timeout=60".into());
        assert_eq!(
            crate::rtsp::server::handlers::handle_setup(&wrong, &st, &mut s).status,
            454
        );
    }

    #[test]
    fn on_demand_off_unknown_path_is_404_and_creates_nothing() {
        let (st, rx) = crate::rtsp::server::test_state_on_demand(false);
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/new", SDP_MP2T), &st, &mut s).status,
            404
        );
        assert!(st.mounts.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err(), "nothing queued");
    }

    #[test]
    fn an_on_demand_path_with_a_control_byte_is_refused_and_creates_nothing() {
        for uri in ["rtsp://h/a\tb", "rtsp://h/a\nb", "rtsp://h/a\0b"] {
            let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
            let mut s = ServerSessionState::new();
            let r = handle_announce(&announce(uri, SDP_MP2T), &st, &mut s);
            assert_eq!(
                r.status, 404,
                "{uri:?}: a mount with a control byte was created"
            );
            assert!(
                st.mounts.lock().unwrap().is_empty(),
                "{uri:?}: table must stay empty"
            );
            assert!(rx.try_recv().is_err(), "{uri:?}: nothing may be queued");
            assert!(s.publisher().is_none());
        }
    }

    #[test]
    fn on_demand_on_unknown_path_creates_and_queues_a_publish_mount() {
        let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/new", SDP_MP2T), &st, &mut s).status,
            200
        );
        let in_table = match st.mounts.lock().unwrap().get("/new") {
            Some(MountEntry::Publish(m)) => m.clone(),
            _ => panic!("/new is not a publish mount"),
        };
        let queued = rx.try_recv().expect("the new mount was queued");
        assert!(Arc::ptr_eq(&queued, &in_table));
        assert_eq!(queued.path, "/new");
        assert!(queued.publisher.lock().unwrap().info.is_some());
        assert!(s.publisher().is_some());
    }

    #[test]
    fn a_failed_adapter_build_leaves_no_mount_and_no_queue_entry() {
        use crate::rtsp::server::publish::adapter_es::FAIL_BUILD_MUXER;
        const SDP_ES: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=control:streamid=0\r\n";
        let active = |st: &Arc<ServerState>| {
            st.publish_counters
                .active_publishers
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
        FAIL_BUILD_MUXER.with(|f| f.set(true));
        let mut s = ServerSessionState::new();
        let r = handle_announce(&announce("rtsp://h/new", SDP_ES), &st, &mut s);
        FAIL_BUILD_MUXER.with(|f| f.set(false));
        assert_eq!(r.status, 500);
        assert!(st.mounts.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
        assert_eq!(active(&st), 0);
        assert!(s.publisher().is_none());

        let r = handle_announce(&announce("rtsp://h/new", SDP_ES), &st, &mut s);
        assert_eq!(r.status, 200);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err(), "exactly one handle is queued");
        assert_eq!(active(&st), 1);
    }

    fn publisher_info() -> PublisherInfo {
        PublisherInfo {
            peer: "127.0.0.1:5000".parse().unwrap(),
            shape: PublishShape::Mp2t,
            since: SystemTime::now(),
            generation: 0,
        }
    }

    #[test]
    fn an_on_demand_mount_holds_its_publisher_when_it_is_queued() {
        let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
        let mut mounts = st.mounts.lock().unwrap();
        let (m, generation) =
            create_on_demand_mount(&st, &mut mounts, "/new", publisher_info()).expect("created");
        drop(mounts);
        let queued = rx.try_recv().expect("queued");
        assert!(Arc::ptr_eq(&queued, &m));
        assert!(queued.holds_publisher(generation), "queued while unclaimed");
        assert_eq!(
            st.publish_counters
                .active_publishers
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    #[test]
    fn a_refused_queue_rolls_the_claim_back() {
        let (st, _rx) = crate::rtsp::server::test_state_on_demand(true);
        st.publish_queue_tx.lock().unwrap().take(); // queue closed: try_send fails
        let mut mounts = st.mounts.lock().unwrap();
        assert!(create_on_demand_mount(&st, &mut mounts, "/new", publisher_info()).is_none());
        assert!(mounts.is_empty());
        assert_eq!(
            st.publish_counters
                .active_publishers
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn on_demand_full_queue_is_503_and_leaves_no_mount() {
        let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
        for i in 0..crate::rtsp::server::PUBLISH_QUEUE_BOUND {
            let mut s = ServerSessionState::new();
            let uri = format!("rtsp://h/p{i}");
            assert_eq!(
                handle_announce(&announce(&uri, SDP_MP2T), &st, &mut s).status,
                200,
                "announce {i}"
            );
        }
        let mut s = ServerSessionState::new();
        let r = handle_announce(&announce("rtsp://h/overflow", SDP_MP2T), &st, &mut s);
        assert_eq!(r.status, 503);
        assert!(s.publisher().is_none());
        let mounts = st.mounts.lock().unwrap();
        assert!(!mounts.contains_key("/overflow"), "no orphan mount");
        assert_eq!(mounts.len(), crate::rtsp::server::PUBLISH_QUEUE_BOUND);
        drop(mounts);
        // Draining one slot lets the next on-demand ANNOUNCE in.
        rx.try_recv().unwrap();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/overflow", SDP_MP2T), &st, &mut s).status,
            200
        );
    }

    #[test]
    fn on_demand_mount_cap_is_503_until_a_mount_is_removed() {
        let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
        // A registered publish mount never counts toward the cap.
        st.mounts.lock().unwrap().insert(
            "/registered".into(),
            MountEntry::Publish(PublishMountState::new("/registered", 8, Default::default())),
        );
        for i in 0..crate::rtsp::server::ON_DEMAND_MOUNT_CAP {
            let mut s = ServerSessionState::new();
            let uri = format!("rtsp://h/p{i}");
            assert_eq!(
                handle_announce(&announce(&uri, SDP_MP2T), &st, &mut s).status,
                200,
                "announce {i}"
            );
            // Take each handle so the queue bound never fires first.
            rx.try_recv().expect("queued");
        }
        let mut s = ServerSessionState::new();
        let r = handle_announce(&announce("rtsp://h/over", SDP_MP2T), &st, &mut s);
        assert_eq!(r.status, 503);
        assert!(s.publisher().is_none());
        assert!(!st.mounts.lock().unwrap().contains_key("/over"));
        assert!(rx.try_recv().is_err(), "nothing queued for a refused mount");
        // What `RtspServer::remove_mount` does to the table frees a slot.
        assert!(st.mounts.lock().unwrap().remove("/p0").is_some());
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/over", SDP_MP2T), &st, &mut s).status,
            200
        );
    }

    #[test]
    fn on_demand_closed_queue_is_503() {
        let (st, _rx) = crate::rtsp::server::test_state_on_demand(true);
        // What `RtspServer::stop` does: take the queue's sender.
        st.publish_queue_tx.lock().unwrap().take();
        let mut s = ServerSessionState::new();
        assert_eq!(
            handle_announce(&announce("rtsp://h/new", SDP_MP2T), &st, &mut s).status,
            503
        );
        assert!(st.mounts.lock().unwrap().is_empty());
    }

    #[test]
    fn on_demand_racing_announces_on_one_new_path_create_one_mount() {
        let (st, rx) = crate::rtsp::server::test_state_on_demand(true);
        let barrier = std::sync::Barrier::new(8);
        let statuses: Vec<u16> = std::thread::scope(|sc| {
            let joins: Vec<_> = (0..8)
                .map(|_| {
                    sc.spawn(|| {
                        let mut s = ServerSessionState::new();
                        barrier.wait();
                        let st_code =
                            handle_announce(&announce("rtsp://h/race", SDP_MP2T), &st, &mut s)
                                .status;
                        // Keep the publisher (its Drop releases the slot)
                        // until every thread has announced.
                        (st_code, s)
                    })
                })
                .collect();
            let results: Vec<_> = joins.into_iter().map(|j| j.join().unwrap()).collect();
            results.into_iter().map(|(c, _s)| c).collect()
        });
        assert_eq!(
            statuses.iter().filter(|&&c| c == 200).count(),
            1,
            "{statuses:?}"
        );
        assert_eq!(
            statuses.iter().filter(|&&c| c == 403).count(),
            7,
            "{statuses:?}"
        );
        assert_eq!(st.mounts.lock().unwrap().len(), 1);
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err(), "queued exactly once");
    }
}
