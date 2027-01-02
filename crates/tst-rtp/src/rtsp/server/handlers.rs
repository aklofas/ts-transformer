//! RTSP request handlers — dispatched from `session.rs`'s per-session
//! state machine. Shared helpers (`server_header`, `error_response`,
//! `challenge_response`), OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE,
//! TEARDOWN, and GET_PARAMETER are all fully implemented. ANNOUNCE and
//! RECORD (publisher direction) are implemented in
//! `super::publish::handlers`; `handle_setup` routes a `mode=record`
//! SETUP there too, and `handle_teardown`/`handle_pause` have publisher
//! arms below.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;

use crate::rtsp::message::{RtspMethod, RtspRequest, RtspResponse};
use crate::rtsp::server::ServerState;
use crate::rtsp::server::auth::{
    AuthVerifyError, Credential, VerifyContext, build_challenge, verify_credentials_with,
};
use crate::rtsp::server::builder::AuthScheme;
use crate::rtsp::server::mount::MountEntry;
use crate::rtsp::server::mount_rules::{Direction, MountPolicy};
use crate::rtsp::server::path::{extract_mount_path, publisher_mount_path};
use crate::rtsp::server::session::{
    Playback, ReaderSession, ReaderTransport, Role, ServerSessionState,
};

/// `Server:` header value for outbound responses.
pub(crate) fn server_header() -> String {
    format!("tst-rtp/{}", env!("CARGO_PKG_VERSION"))
}

/// Build a 4xx/5xx error response with copied CSeq + Server header.
pub(crate) fn error_response(req: &RtspRequest, status: u16, reason: &str) -> RtspResponse {
    let mut headers = HashMap::new();
    if let Some(cseq) = req.headers.get("cseq") {
        headers.insert("cseq".into(), cseq.clone());
    }
    headers.insert("server".into(), server_header());
    RtspResponse {
        version: req.version,
        status,
        reason: reason.into(),
        headers,
        body: Bytes::new(),
    }
}

/// A 200 OK with the request's CSeq and our `Server:` header; the caller
/// adds the method's own headers and body. (`error_response` builds any
/// status — its name stays for its error callers.)
pub(crate) fn ok_response(req: &RtspRequest) -> RtspResponse {
    error_response(req, 200, "OK")
}

/// 455 for a method that is valid only in a state this session is not in.
pub(crate) fn handle_not_valid_in_state(req: &RtspRequest) -> RtspResponse {
    error_response(req, 455, "Method Not Valid in This State")
}

/// Build a 401 Unauthorized response with a `WWW-Authenticate` challenge
/// in `scheme` and `realm`, the pair the request was checked under, so a
/// `Require` path is challenged even on a server without a builder
/// credential. With `stale` (a Digest answer that did not carry this
/// connection's nonce) the challenge offers a new nonce and ends in
/// `stale=true`, which tells the client to answer again with the same
/// credential (RFC 7616 §3.3): `session.auth_nonce` is replaced and
/// `session.auth_nc_hwm` reset to 0, so nc tracking starts fresh for the
/// new nonce. No other challenge carries a `stale` parameter.
pub(crate) fn challenge_response(
    req: &RtspRequest,
    session: &mut ServerSessionState,
    stale: bool,
    scheme: AuthScheme,
    realm: &str,
) -> RtspResponse {
    let mut response = error_response(req, 401, "Unauthorized");
    if stale {
        // Rotate the nonce so the client's next attempt uses a
        // fresh one. Reset the nc hwm so replay tracking begins
        // fresh under the new nonce.
        session.auth_nonce = crate::rtsp::server::auth::generate_nonce();
        session.auth_nc_hwm = 0;
    }
    let mut challenge = build_challenge(scheme, realm, &session.auth_nonce);
    if stale {
        // A token, never a quoted string (RFC 7616 §3.3).
        challenge.push_str(", stale=true");
    }
    response
        .headers
        .insert("www-authenticate".into(), challenge);
    response
}

/// The mount path the rules key on, and the direction, for this request on
/// this session.
///
/// ANNOUNCE and DESCRIBE name their own path: they key on the request URI,
/// ANNOUNCE publishing and DESCRIBE reading. Every other request on a
/// session that holds a role keys on the role's mount path (so a
/// publisher's `SETUP .../amber/video` still keys on `/amber`) and takes
/// the role's direction: a publisher's SETUP, PLAY, PAUSE, RECORD and
/// TEARDOWN publish, a reader's read. A reader's SETUP is the exception to
/// the key: it may move the reader to another mount, so it keys on the path
/// `handle_setup` resolves from the URI. On an `Idle` session they key on
/// the URI and read.
pub(crate) fn rule_key_and_direction(
    req: &RtspRequest,
    session: &ServerSessionState,
) -> (String, Direction) {
    let uri_keyed = || {
        let dir = if req.method == RtspMethod::Announce {
            Direction::Publish
        } else {
            Direction::Read
        };
        (extract_mount_path(&req.uri), dir)
    };
    if matches!(req.method, RtspMethod::Announce | RtspMethod::Describe) {
        return uri_keyed();
    }
    match &session.role {
        Role::Idle => uri_keyed(),
        // A reader that has not played yet may SETUP another mount, and
        // `handle_setup` re-points it there: key that SETUP on the path the
        // handler resolves, not the mount the reader is leaving.
        Role::Reader(_) if req.method == RtspMethod::Setup => (
            publisher_mount_path(&req.uri, session).unwrap_or_else(|| extract_mount_path(&req.uri)),
            Direction::Read,
        ),
        Role::Reader(r) => (r.mount_path.clone(), Direction::Read),
        // The mount this session's ANNOUNCE claimed; a publisher SETUP
        // never moves it to another mount.
        Role::Publisher(p) => (p.mount.path.clone(), Direction::Publish),
    }
}

/// Whether a refusal of this request, keyed on `path`, ends the session's
/// role: only when the key is the role's own mount. ANNOUNCE and DESCRIBE
/// name their own path and an `Idle` session has no role; a reader's SETUP
/// keys on the mount it names, which is its own only when it equals the
/// reader's mount (`/open/trackID=1` from a reader of `/open` is); every
/// other request of a session with a role keys on that role's mount.
fn keyed_on_own_role(req: &RtspRequest, session: &ServerSessionState, path: &str) -> bool {
    if matches!(req.method, RtspMethod::Announce | RtspMethod::Describe) {
        return false;
    }
    match &session.role {
        Role::Idle => false,
        Role::Reader(r) if req.method == RtspMethod::Setup => r.mount_path == path,
        Role::Reader(_) | Role::Publisher(_) => true,
    }
}

/// The method's text for the Digest check when `method` is admitted
/// through the mount rules; `None` for OPTIONS and GET_PARAMETER, which
/// never are. No wildcard arm: a new method does not compile until it is
/// classified here.
pub(crate) fn gated_method(method: RtspMethod) -> Option<&'static str> {
    match method {
        RtspMethod::Describe => Some("DESCRIBE"),
        RtspMethod::Announce => Some("ANNOUNCE"),
        RtspMethod::Setup => Some("SETUP"),
        RtspMethod::Play => Some("PLAY"),
        RtspMethod::Record => Some("RECORD"),
        RtspMethod::Pause => Some("PAUSE"),
        RtspMethod::Teardown => Some("TEARDOWN"),
        RtspMethod::Options | RtspMethod::GetParameter => None,
    }
}

/// Whether the request's `Session` header names a session this connection
/// does not hold: an id that is not the connection's, or any id on a
/// connection that has none. The id is the token before any `;timeout=`
/// (RFC 2326 §12.37), which a client may send back. A request without the
/// header names none.
pub(crate) fn names_another_session(req: &RtspRequest, session: &ServerSessionState) -> bool {
    req.headers
        .get("session")
        .is_some_and(|hdr| Some(hdr.split(';').next().unwrap_or("").trim()) != session.session_id())
}

/// Admit a gated request against the mount rules, before its handler runs.
/// Returns `Ok(())` if the request may proceed; otherwise the response to
/// send: the `Refuse` status (no challenge; it is not a 401, so it never
/// counts toward the three-401 close) or a 401 challenge. `method_str` is
/// [`gated_method`]'s text for the request.
pub(crate) fn authorize_request(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
    method_str: &str,
) -> Result<(), RtspResponse> {
    let (path, dir) = rule_key_and_direction(req, session);
    let auth_header = req.headers.get("authorization").map(String::as_str);
    let credential_checked: bool;
    // One reading of the table: the policy, and the challenge (scheme and
    // realm) that the check and its 401 use, the server's own credential
    // included.
    let decision = state.mount_rules.decision(&path, dir);
    let (scheme, realm) = (decision.scheme, decision.realm.as_str());
    let ctx = VerifyContext {
        scheme,
        realm,
        accept_digest_without_qop: state.builder.accept_digest_without_qop,
    };
    let verified = match &decision.policy {
        MountPolicy::Refuse(status) => {
            // A refusal keyed on the session's own role ends that role: a
            // publisher refused at RECORD or TEARDOWN stops. One that
            // concerns another mount (a reader's SETUP elsewhere) leaves
            // the role and its stream alone.
            if keyed_on_own_role(req, session, &path) {
                // Unlike TEARDOWN, a refusal keeps the connection open, so
                // it may set up a new role.
                session.end_role_keeping_the_connection();
            }
            return Err(error_response(req, status.code(), status.reason()));
        }
        MountPolicy::Open => return Ok(()),
        MountPolicy::Inherit => {
            let Some(auth_cfg) = state.builder.auth.as_ref() else {
                return Ok(()); // No auth configured — allow.
            };
            credential_checked = true;
            verify_credentials_with(
                auth_header,
                method_str,
                &req.uri,
                &ctx,
                &[Credential {
                    username: &auth_cfg.username,
                    password: &auth_cfg.password,
                }],
                &session.auth_nonce,
                &mut session.auth_nc_hwm,
            )
        }
        MountPolicy::Require(creds) => {
            credential_checked = true;
            let creds: Vec<Credential<'_>> = creds.iter().map(Credential::from).collect();
            verify_credentials_with(
                auth_header,
                method_str,
                &req.uri,
                &ctx,
                &creds,
                &session.auth_nonce,
                &mut session.auth_nc_hwm,
            )
        }
    };
    #[cfg(test)]
    if verified.is_err() {
        state.mount_rules.pause_before_challenge();
    }
    match verified {
        Ok(()) => {
            // Tells the session loop this request passed a credential check,
            // the only kind of success that may reset the 401 counter.
            session.request_authenticated = credential_checked;
            Ok(())
        }
        Err(AuthVerifyError::StaleNonce) => {
            // A 401 with a new nonce and `stale=true`: the client is told to
            // answer again with the credential it has. Nothing was checked
            // but the nonce, so the session loop counts no strike for it.
            session.stale_challenged = true;
            Err(challenge_response(req, session, true, scheme, realm))
        }
        Err(_) => {
            // A credential that was sent and refused counts on the rule; the
            // first challenge every client gets (no header) and a stale
            // nonce (challenged again above, not a guess) do not.
            if auth_header.is_some() {
                decision.count_refused_credential(dir);
            }
            Err(challenge_response(req, session, false, scheme, realm))
        }
    }
}

/// OPTIONS handler — RFC 7826 §10.1 / RFC 2326 §10.1.
///
/// Returns the list of supported methods in the `Public:` header.
/// OPTIONS itself never requires auth (it's the connectivity probe).
#[allow(unused_variables)]
pub(crate) fn handle_options(req: &RtspRequest, state: &Arc<ServerState>) -> RtspResponse {
    let mut resp = ok_response(req);
    resp.headers.insert(
        "public".into(),
        "OPTIONS, DESCRIBE, ANNOUNCE, SETUP, PLAY, RECORD, PAUSE, TEARDOWN, GET_PARAMETER".into(),
    );
    resp
}

/// DESCRIBE handler — RFC 7826 §10.2.
///
/// 1. Admitted before this runs ([`authorize_request`]: 401 if
///    missing/wrong/stale).
/// 2. Extract mount path from request URI; look up in state.mounts.
/// 3. 404 if mount not registered.
/// 4. 200 OK with `Content-Type: application/sdp` + SDP body from
///    `Sdp::build_for_mount`, and a `Content-Base` ([`content_base`]).
pub(crate) fn handle_describe(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    // Extract mount path. URI may be a full rtsp://host/path or a
    // path-only "/path" form (some cameras send relative URIs).
    let mount_path = extract_mount_path(&req.uri);
    let mounts = match state.mounts.lock() {
        Ok(m) => m,
        Err(_) => return error_response(req, 500, "Internal Server Error"),
    };
    let mount = match mounts.get(&mount_path) {
        Some(m) => m.clone(),
        None => {
            // Mount not found: return 404.
            return error_response(req, 404, "Not Found");
        }
    };
    drop(mounts);

    // `o=` and a unicast `c=` name the address this client connected to
    // (a server bound to `0.0.0.0` or `::` has no other to name), canonical:
    // an IPv4 client of a dual-stack listener reads an IPv4 address, not
    // the IPv4-mapped IPv6 one its connection has.
    let local_addr = match session
        .local_addr
        .or_else(|| *state.local_addr.lock().unwrap())
    {
        Some(addr) => addr,
        None => return error_response(req, 500, "Internal Server Error"),
    };
    let body = crate::sdp::Sdp::build_for_mount(
        &mount_path,
        local_addr.ip().to_canonical(),
        mount.multicast_group().zip(mount.multicast_ttl()),
    );

    let mut resp = ok_response(req);
    resp.headers
        .insert("content-type".into(), "application/sdp".into());
    resp.headers
        .insert("content-length".into(), body.len().to_string());
    // RFC 2326 C.1.1: a client resolves the description's `a=control` URIs
    // against Content-Base, so it is absolute (a client may ignore a
    // relative one; ours does) and holds no query: against `…/live?x=1/` an
    // RFC 3986 resolver makes `trackID=0` into `…/trackID=0`, off the
    // mount, and a client that appends puts it inside the query.
    let tls = matches!(
        state.builder.bind_url.scheme(),
        crate::url::RtspScheme::Rtsps
    );
    resp.headers.insert(
        "content-base".into(),
        content_base(&req.uri, &mount_path, tls, local_addr),
    );
    resp.body = body;
    resp
}

/// The `Content-Base` of a DESCRIBE reply for the mount at `mount_path`:
/// the scheme and host of an absolute request URI, else the server's
/// scheme and the address the request arrived on; then the mount's path
/// and exactly one `/`.
fn content_base(uri: &str, mount_path: &str, tls: bool, local_addr: SocketAddr) -> String {
    let origin = absolute_origin(uri).unwrap_or_else(|| {
        let scheme = if tls { "rtsps" } else { "rtsp" };
        let port = local_addr.port();
        match local_addr.ip().to_canonical() {
            std::net::IpAddr::V4(ip) => format!("{scheme}://{ip}:{port}"),
            std::net::IpAddr::V6(ip) => format!("{scheme}://[{ip}]:{port}"),
        }
    });
    format!("{origin}{}/", mount_path.trim_end_matches('/'))
}

/// `scheme://host[:port]` of an absolute `rtsp` or `rtsps` URI, without a
/// userinfo (RFC 7826 §20.2.1's `rtsp-URI` has none); `None` for any other
/// URI and for one with an empty host.
fn absolute_origin(uri: &str) -> Option<String> {
    let scheme_len = ["rtsp://", "rtsps://"]
        .into_iter()
        .find(|s| {
            uri.get(..s.len())
                .is_some_and(|h| h.eq_ignore_ascii_case(s))
        })?
        .len();
    let rest = &uri[scheme_len..];
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| format!("{}{host}", &uri[..scheme_len]))
}

/// The TCP-interleaved channel pair of a SETUP, reader or publisher: the
/// `requested` one when its two channels differ and neither is `in_use`,
/// otherwise the lowest free even/odd pair. Channels are scoped to one
/// connection (RFC 2326 §10.12), so `in_use` is what that connection holds.
/// RFC 2326 §12.39 lets the client name the channels and gives a server no
/// leave to pick others (RFC 7826 §18.54 does), and some peers use the
/// channels they asked for without reading the answer. A request need not be
/// even/odd or adjacent. `None` only when every even/odd pair is taken.
pub(crate) fn interleaved_pair(requested: Option<(u8, u8)>, in_use: &[u8]) -> Option<(u8, u8)> {
    let free = |(a, b): (u8, u8)| a != b && !in_use.contains(&a) && !in_use.contains(&b);
    requested.filter(|&p| free(p)).or_else(|| {
        (0..=u8::MAX - 1)
            .step_by(2)
            .map(|a| (a, a + 1))
            .find(|&p| free(p))
    })
}

/// Why this server cannot serve the transport-spec `spec` of a SETUP for
/// `mount`, or `None` when it can (the `461` of [`handle_setup`]): one
/// reading for every spec of a request's list, reader or publisher.
/// - A profile other than `RTP/AVP` over UDP or TCP (`RTP/SAVP`,
///   `RTP/AVPF`, …): the server sends and takes plain RTP only.
/// - A transport that is not TCP-interleaved on a server that does not
///   allow media over UDP
///   ([`RtspServerBuilder::allow_udp_media`](crate::RtspServerBuilder::allow_udp_media);
///   by default an `rtsps://` server, whose media would otherwise leave the
///   TLS connection).
/// - `mode=record` against a local (muxer-backed) mount: only a publish
///   mount accepts a publisher.
/// - TCP-interleaved against a multicast mount (RFC 7826 §13.3).
/// - `multicast` against a unicast mount, or unicast UDP without a
///   `client_port` pair: the server fans RTP out to `client_port.0` and
///   RTCP to `client_port.1`, and an absent pair cannot be defaulted to
///   `0-0` (that would point the fan-out at privileged port 0). A
///   malformed pair does not parse: [`TransportRefusal::Malformed`].
///
/// A multicast mount serves its group to a `unicast` or unmarked UDP spec
/// as well: this library's client asks for `unicast` and plays the group
/// the reply names.
fn transport_refusal(
    spec: &crate::rtsp::transport_negotiation::TransportResponse,
    mount: &MountEntry,
    udp_media_allowed: bool,
) -> Option<&'static str> {
    use crate::rtsp::transport_negotiation::RtspTransportKind;
    let interleaved = spec.kind == RtspTransportKind::TcpInterleaved;
    if !spec.rtp_avp {
        Some("the profile is not RTP/AVP")
    } else if !interleaved && !udp_media_allowed {
        Some("this server does not allow media over UDP")
    } else if spec.mode.as_deref() == Some("record") && matches!(mount, MountEntry::Local(_)) {
        Some("mode=record against a local mount")
    } else if mount.is_multicast() {
        interleaved.then_some("TCP-interleaved against a multicast mount")
    } else if spec.multicast {
        Some("multicast against a unicast mount")
    } else if !interleaved && spec.client_port.is_none() {
        Some("unicast UDP without client_port")
    } else {
        None
    }
}

/// SETUP handler — RFC 7826 §10.4 / RFC 2326 §12.10. Auth-gated.
/// Allocates per-session transport (UDP socket pair or interleaved
/// channel pair); returns 200 with Session + Transport response.
///
/// A `mode=record` SETUP against a publish mount is routed to
/// [`super::publish::handlers::handle_setup_record`] instead — see the
/// `(MountEntry, is_record)` match right after the Transport header is
/// parsed, below.
///
/// Rejection codes:
/// - 401 Unauthorized — auth check fails (via `authorize_request`).
/// - 404 Not Found — mount path not registered, or a publisher session's
///   SETUP outside the mount it announced (answered like a missing mount).
/// - 400 Bad Request — Transport header missing, or its first spec
///   malformed and no later spec served.
/// - 461 Unsupported Transport — no spec of the Transport header can be
///   served for this mount (see [`transport_refusal`]), the first one for
///   a reason other than being malformed; reader or publisher.
/// - 455 Method Not Valid in This State — a reader-direction SETUP (no
///   `mode=record`) on a session that announced a publisher; one
///   connection holds one role. Also a playing or paused reader's second
///   SETUP for a transport the server can serve (one it cannot serve is 461).
/// - 453 Not Enough Bandwidth — a reader's SETUP while every reader slot
///   is held ([`RtspServerBuilder::max_readers`](crate::RtspServerBuilder::max_readers));
///   the connection is closed after the reply. Checked after every status
///   above and before the transport is allocated, so a request refused by
///   any status above takes no slot and a reader over the cap binds no UDP
///   port pair.
/// - 500 Internal Server Error — UDP socket bind failure, no free
///   interleaved channel pair, or poisoned mutex. A slot taken for the
///   request is freed again.
///
/// On 200, mutates `session` with: `session_id`, `mount_path`,
/// `transport`, and either `udp_sockets` (unicast UDP) or
/// `interleaved_channels` (TCP-interleaved). Multicast SETUP responses
/// reuse the per-mount sender task so no per-session socket pair
/// is allocated; the response just points the client at the multicast
/// group.
///
/// A unicast reader's `Transport` answer ends in `;ssrc=<eight upper-case
/// hex digits>`: the SSRC of the session's RTP, the same for every PLAY of
/// the session. A multicast answer names none.
pub(crate) fn handle_setup(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    // Look up the mount. A session that has already announced a
    // publisher gets first crack at resolving the path via its own
    // announced `a=control` values (handles non-standard control
    // conventions like gst-rtsp-server's bare `stream=N`); anything else
    // (a pre-ANNOUNCE SETUP, a reader, or a segment that doesn't match
    // what this session announced) falls back to the fixed-prefix form.
    let mount_path =
        publisher_mount_path(&req.uri, session).unwrap_or_else(|| extract_mount_path(&req.uri));
    // A publisher holds one mount. A SETUP naming another is answered as a
    // missing mount before any lookup, so it cannot reveal that mount (or
    // its type) past a `Refuse(NotFound)` rule.
    if session
        .publisher()
        .is_some_and(|p| p.mount.path != mount_path)
    {
        return error_response(req, 404, "Not Found");
    }
    let mounts = match state.mounts.lock() {
        Ok(m) => m,
        Err(_) => return error_response(req, 500, "Internal Server Error"),
    };
    let mount = match mounts.get(&mount_path) {
        Some(m) => m.clone(),
        None => return error_response(req, 404, "Not Found"),
    };
    drop(mounts);

    // Read the Transport request header: its specs in the client's order
    // of preference, of which the first this server can serve for this
    // mount is chosen (`choose_transport`). Here, after admission and the
    // lookup, a refusal reveals nothing about the path. The wire response
    // is a bare 400 or 461 (a client gains nothing from the detail); the
    // debug lines exist so a server operator can tell a missing header
    // from a malformed or an unserved one — the parse layer's own debug
    // line (see `parse_u16_pair`) names which specific check failed.
    let transport_str = match req.headers.get("transport") {
        Some(t) => t.as_str(),
        None => {
            tracing::debug!(
                target: "tst_rtp::server",
                "SETUP rejected 400: no Transport header"
            );
            return error_response(req, 400, "Bad Request");
        }
    };
    use crate::rtsp::transport_negotiation::{TransportRefusal, choose_transport};
    let udp_media_allowed = state.builder.udp_media_allowed();
    let parsed = match choose_transport(transport_str, |spec| {
        transport_refusal(spec, &mount, udp_media_allowed)
    }) {
        Ok(p) => p,
        // Debug-capture (`?`): the header is untrusted wire input;
        // escape control characters instead of logging them raw.
        Err(TransportRefusal::Malformed) => {
            tracing::debug!(
                target: "tst_rtp::server",
                transport = ?transport_str,
                "SETUP rejected 400: malformed Transport header"
            );
            return error_response(req, 400, "Bad Request");
        }
        Err(TransportRefusal::Unserved(why)) => {
            tracing::debug!(
                target: "tst_rtp::server",
                transport = ?transport_str,
                why,
                "SETUP rejected 461: no transport this server can serve"
            );
            return error_response(req, 461, "Unsupported Transport");
        }
    };

    // Route a publisher's SETUP (`mode=record`) to the publish handlers;
    // a reader's SETUP (no `mode=`, or any value other than "record")
    // falls through to the existing unicast/multicast allocation below —
    // `MountEntry`'s accessors (`fanout`/`is_multicast`/...) already
    // treat a publish mount and a local mount uniformly for readers, so
    // a publish-mount reader needs no special casing past this match.
    let is_record = parsed.mode.as_deref() == Some("record");
    match (&mount, is_record) {
        (MountEntry::Publish(m), true) => {
            return crate::rtsp::server::publish::handlers::handle_setup_record(
                req,
                state,
                session,
                &parsed,
                &mount_path,
                m,
            );
        }
        // Nothing reaches this arm: `transport_refusal` refuses `mode=record`
        // against a local (muxer-backed) mount, so `choose_transport` hands
        // back no such spec. It stays so that a change there cannot make a
        // local mount take a publisher.
        (MountEntry::Local(_), true) => {
            return error_response(req, 461, "Unsupported Transport");
        }
        (MountEntry::Publish(_), false) | (MountEntry::Local(_), false) => {}
    }
    // One role per session: a connection that announced a publisher
    // cannot also become a reader (the session registry, and through it
    // `stop()`'s notice, names one mount per session). A reader that is
    // playing or paused cannot be re-pointed at another mount either: the
    // running fanout would keep serving the old one.
    match &session.role {
        Role::Publisher(_)
        | Role::Reader(ReaderSession {
            playback: Playback::Playing { .. } | Playback::Paused,
            ..
        }) => return handle_not_valid_in_state(req),
        Role::Idle | Role::Reader(_) => {}
    }

    let is_multicast = mount.is_multicast();
    use crate::rtsp::transport_negotiation::RtspTransportKind;

    // A reader holds one of the server's reader slots until its role ends.
    // The slot is taken after every refusal of the request itself and
    // before any transport is allocated, so a reader over the cap binds no
    // UDP port pair; a later failure drops the guard and frees the slot. A
    // reader set up again keeps the one it holds, so re-pointing it never
    // needs a second slot.
    let new_slot = if session.reader_slot.is_some() {
        None
    } else {
        match crate::rtsp::server::session::ReaderSlot::reserve(state) {
            Some(slot) => Some(slot),
            None => {
                tracing::warn!(
                    target: "tst_rtp::server",
                    peer = %session.peer_addr,
                    max_readers = state.builder.max_readers.unwrap_or_default(),
                    "max readers reached; refusing a reader SETUP and closing the connection"
                );
                session.close_after_reply = true;
                return error_response(req, 453, "Not Enough Bandwidth");
            }
        }
    };

    // The session's one RTP source. A unicast reply names its SSRC
    // (`ssrc=`, eight hex digits: RFC 2326 §12.39, "the RTP SSRC value that
    // ... will be (response) used by the media server"), so a reader can
    // take that source and no other from its first packet on. A multicast
    // reply names none: the group's sender draws its own SSRC when it
    // starts, and this handler does not know it.
    let rtp = crate::rtsp::server::session::ReaderRtp::new();
    // Allocate transport-specific server state + build the response
    // header.
    let session_id = generate_session_id();
    let transport_response_header: String;
    let reader_transport: ReaderTransport;
    match parsed.kind {
        RtspTransportKind::Udp => {
            if is_multicast {
                // Multicast SETUP: server points the client at the
                // group; the per-mount multicast sender task is
                // already publishing there.
                let (group, ttl) = match (mount.multicast_group(), mount.multicast_ttl()) {
                    (Some(group), Some(ttl)) => (group, ttl),
                    _ => unreachable!("multicast path gated above"),
                };
                // Guard: group port 65535 has no valid RTCP companion
                // port (65536 overflows u16). Emit a single-port range
                // in that case rather than wrapping to 0. Mirrors the
                // guard in transport_negotiation::bind_rtp_rtcp_pair
                // (rtp_port == u16::MAX) and the transport.rs
                // companion-port fallbacks.
                let port_range = match group.port().checked_add(1) {
                    Some(rtcp_port) => format!("{}-{}", group.port(), rtcp_port),
                    None => group.port().to_string(),
                };
                transport_response_header = format!(
                    "RTP/AVP;multicast;destination={};port={};ttl={}",
                    group.ip(),
                    port_range,
                    ttl,
                );
                reader_transport = ReaderTransport::Multicast;
            } else {
                let Some(client_port) = parsed.client_port else {
                    unreachable!("an absent client_port is refused above")
                };
                // Unicast UDP: bind a server-side RTP+RTCP port pair, on the
                // address this reader connected to. On a listener bound to
                // the wildcard address the system would otherwise pick the
                // media's source address by its route to the reader, and a
                // client that takes media only from the address it dialled
                // would drop it all. Where that address cannot be bound by
                // its IP alone (a scoped IPv6 address), the pair is bound on
                // the listener's address.
                let on_connection = session
                    .local_addr
                    .and_then(|local| bind_server_udp_pair(local.ip()).ok());
                let pair = match on_connection {
                    Some(pair) => Ok(pair),
                    None => {
                        // Copied out: no bind runs under the lock.
                        let listener = *state.local_addr.lock().unwrap();
                        match listener {
                            Some(addr) => bind_server_udp_pair(addr.ip()),
                            None => return error_response(req, 500, "Internal Server Error"),
                        }
                    }
                };
                let (rtp_sock, rtcp_sock, server_rtp_port) = match pair {
                    Ok(t) => t,
                    Err(_) => return error_response(req, 500, "Internal Server Error"),
                };
                // bind_server_udp_pair already guarantees server_rtp_port
                // != u16::MAX, so the companion can't overflow; use
                // checked_add defensively (the +1 companion-port bug
                // class) and fail closed if that invariant ever changes.
                let server_rtcp_port = match server_rtp_port.checked_add(1) {
                    Some(p) => p,
                    None => return error_response(req, 500, "Internal Server Error"),
                };
                transport_response_header = format!(
                    "RTP/AVP;unicast;client_port={}-{};server_port={}-{};ssrc={:08X}",
                    client_port.0, client_port.1, server_rtp_port, server_rtcp_port, rtp.ssrc,
                );
                reader_transport = ReaderTransport::Udp {
                    sockets: (rtp_sock, rtcp_sock),
                    negotiated: parsed.clone(),
                };
            }
        }
        RtspTransportKind::TcpInterleaved => {
            // Nothing is in use: a connection holds one role and a reader
            // one track, so what an earlier SETUP held ends with this one.
            let Some((base, companion)) = interleaved_pair(parsed.interleaved, &[]) else {
                return error_response(req, 500, "Internal Server Error");
            };
            reader_transport = ReaderTransport::Interleaved {
                channels: (base, companion),
            };
            transport_response_header = format!(
                "RTP/AVP/TCP;unicast;interleaved={base}-{companion};ssrc={:08X}",
                rtp.ssrc
            );
        }
    }

    if let Some(slot) = new_slot {
        session.reader_slot = Some(slot);
    }
    session.set_role(Role::Reader(ReaderSession {
        session_id: session_id.clone(),
        mount_path,
        mount: mount.identity(),
        setup_uri: req.uri.clone(),
        transport: reader_transport,
        playback: Playback::Ready,
        rtp,
    }));

    let mut resp = ok_response(req);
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

/// Generate a 16-hex-char session ID. Per RFC 7826 §17.3.2, session IDs
/// must be at least 8 characters; 16 hex is generous and avoids
/// collisions across concurrent SETUPs.
pub(crate) fn generate_session_id() -> String {
    let mut buf = [0u8; 8];
    if getrandom::fill(&mut buf).is_err() {
        // Fallback: timestamp-based. getrandom only fails on platforms
        // without an OS RNG, which we don't target.
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        buf.copy_from_slice(&nanos.to_be_bytes());
    }
    let mut s = String::with_capacity(16);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// Bind a fresh server-side UDP RTP+RTCP socket pair on `bind_ip` through
/// the client's allocator: an even kernel-picked RTP port, RTCP on RTP+1
/// (RFC 3550 section 11), so a peer that derives the pair from one port
/// sends its RTCP where it is read.
///
/// Returns `(rtp_socket, rtcp_socket, rtp_port)`. Each socket is wrapped
/// as `Arc<tokio::net::UdpSocket>` so it can be cloned into the
/// per-peer fan-out task.
pub(crate) fn bind_server_udp_pair(
    bind_ip: std::net::IpAddr,
) -> Result<
    (
        std::sync::Arc<tokio::net::UdpSocket>,
        std::sync::Arc<tokio::net::UdpSocket>,
        u16,
    ),
    std::io::Error,
> {
    use crate::rtsp::transport_negotiation::{PortChoice, bind_rtp_rtcp_pair};
    let (rtp_std, rtcp_std, rtp_port) =
        bind_rtp_rtcp_pair(bind_ip, PortChoice::KernelPick { even: true })
            .map_err(std::io::Error::other)?;
    rtp_std.set_nonblocking(true)?;
    rtcp_std.set_nonblocking(true)?;
    let rtp = tokio::net::UdpSocket::from_std(rtp_std)?;
    let rtcp = tokio::net::UdpSocket::from_std(rtcp_std)?;
    Ok((
        std::sync::Arc::new(rtp),
        std::sync::Arc::new(rtcp),
        rtp_port,
    ))
}

/// Returns the UDP target address for a unicast PLAY: preserves the
/// client's IP from the TCP control connection and substitutes the
/// RTP port that the client advertised in its SETUP `client_port` field.
/// An IPv6 peer's scope id is kept: it names the interface a link-local
/// address is reached by.
///
/// Separating this from `handle_play` makes it directly unit-testable
/// without setting up a full `ServerState`.
pub(crate) fn compute_udp_play_target(peer: SocketAddr, client_rtp_port: u16) -> SocketAddr {
    let mut target = peer;
    target.set_port(client_rtp_port);
    target
}

/// PLAY handler — RFC 7826 §13.4 / RFC 2326 §10.5.
///
/// Subscribes the session to the mount's broadcast fanout channel and
/// spawns the per-peer fanout task with the SETUP-allocated transport.
/// Invokes `spawn_peer_fanout` to wire the fan-out to the per-peer task.
///
/// Rejection codes:
/// - 401 Unauthorized — auth check fails.
/// - 454 Session Not Found — the session is `Idle` (PLAY before SETUP),
///   or (refused in `dispatch` before this runs) the `Session` header
///   names another session.
/// - 455 Method Not Valid in This State — the session announced a
///   publisher (one role per connection).
/// - 404 Not Found — the reader's mount was removed after its SETUP, or
///   the path now holds another mount; the reader's role ends with it
///   (its reader slot is freed) and the connection stays open.
/// - 500 Internal Server Error — mounts mutex poisoned, or required
///   UDP socket pair missing despite the transport being UDP.
///
/// On 200: returns Session, and for a unicast reader RTP-Info. For
/// multicast mounts the per-mount sender drives sends, so PLAY just
/// confirms; no per-peer task is spawned. For TCP-interleaved unicast the
/// per-session `SessionWriter` (populated by `serve_connection`, plain TCP
/// or TLS) is cloned into `PeerTransport::Interleaved` so
/// the per-peer fanout task can write RFC 7826 §14 `$<channel><len>`
/// frames on the same TCP as the RTSP control responses; the
/// `AsyncMutex` around the writer serializes the two writers. Every
/// fanout of a session sends as the source its SETUP made (one SSRC, one
/// RTP clock, one sequence counter), so a PLAY after PAUSE continues it:
/// RTP time has run on through the pause and the sequence number is the
/// next one; RTP-Info names both.
///
/// A PLAY while the stream plays only answers (RFC 2326 §10.5): the
/// fanout goes on, and RTP-Info names the next sequence number and the RTP
/// time at the moment of the answer. A fanout that has ended by itself (a
/// failed interleaved write) is not playing any more: PLAY starts a new one.
pub(crate) fn handle_play(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    let (session_id, mount_path, own_mount, setup_uri, transport, rtp) = match &session.role {
        // A publisher session never plays (one role per session).
        Role::Publisher(_) => return handle_not_valid_in_state(req),
        Role::Idle => return error_response(req, 454, "Session Not Found"),
        Role::Reader(r) => (
            r.session_id.clone(),
            r.mount_path.clone(),
            r.mount.clone(),
            r.setup_uri.clone(),
            r.transport.clone(),
            r.rtp.clone(),
        ),
    };
    let mounts = match state.mounts.lock() {
        Ok(m) => m,
        Err(_) => return error_response(req, 500, "Internal Server Error"),
    };
    let mount = match mounts.get(&mount_path) {
        Some(m) if m.is(&own_mount) => m.clone(),
        // The reader's own mount was removed (a SETUP answered while
        // `remove_mount` ran is not among the sessions it ends), and the
        // path may hold a mount this reader never set up: a refusal on the
        // reader's own mount, so it ends the role and frees the reader slot.
        _ => {
            drop(mounts);
            session.end_role_keeping_the_connection();
            return error_response(req, 404, "Not Found");
        }
    };
    drop(mounts);

    // Multicast mounts: the per-mount sender already drives
    // sends to the group. PLAY just confirms; no per-peer task spawn.
    // The reply names no RTP-Info: the group's stream did not start at this
    // PLAY, so it has no first packet a `seq` and an `rtptime` could name
    // (RFC 2326 §12.33).
    let is_multicast = mount.is_multicast();
    if is_multicast {
        return play_ok(req, &session_id);
    }

    // A reader that is playing goes on playing: its fanout keeps its place in
    // the mount's queue, so nothing is sent twice and nothing is skipped.
    if let Role::Reader(ReaderSession {
        playback: Playback::Playing { fanout, .. },
        ..
    }) = &session.role
        && !fanout.is_finished()
    {
        let seq = rtp.next_seq.next();
        return play_response_ok(req, &session_id, &setup_uri, seq, rtp.clock.now_ticks());
    }

    // Unicast PLAY: subscribe + spawn per-peer fanout.
    let drop_counter =
        crate::rtsp::server::fanout::PeerDropCounter::with_mount_total(mount.frames_dropped());
    let rx = mount.fanout().subscribe();
    let peer_transport = match transport {
        ReaderTransport::Udp {
            sockets,
            negotiated,
        } => {
            // The fanout sends on the RTP socket; the role keeps the pair,
            // and the session loop reads the reader's reports on the RTCP
            // socket for as long as the role holds it.
            let (rtp_sock, _rtcp_sock) = sockets;
            // SETUP (handle_setup) already rejected a UDP unicast without a
            // client_port (461). Defense-in-depth: never fall back to a
            // bogus port-0 fan-out target — fail closed if it's somehow
            // absent at PLAY time.
            let Some(client_port) = negotiated.client_port else {
                return error_response(req, 500, "Internal Server Error");
            };
            let peer_addr = compute_udp_play_target(session.peer_addr, client_port.0);
            crate::rtsp::server::fanout::PeerTransport::Udp {
                socket: rtp_sock,
                peer_addr,
            }
        }
        ReaderTransport::Interleaved { channels } => {
            // The connection handler stored the session's writer (plain TCP
            // or TLS); the fanout task shares it with the response writer.
            // Only a unit-test session built without a connection has none.
            let Some(writer) = session.writer.clone() else {
                return error_response(req, 500, "Internal Server Error");
            };
            crate::rtsp::server::fanout::PeerTransport::Interleaved {
                writer,
                rtp_channel: channels.0,
                role_ended: session.role_ended.clone(),
                probe: state.interleaved_writes.clone(),
            }
        }
        // Nothing reaches this arm: a reader holds a multicast transport only
        // when its SETUP found a multicast mount, this PLAY found that same
        // mount (or ended the role above) and a mount's kind never changes,
        // so the PLAY of a multicast reader returned above. It stays,
        // answering as that return does, so that the match names every
        // transport.
        ReaderTransport::Multicast => return play_ok(req, &session_id),
    };
    // The session's one source continues: the same SSRC (a client that
    // takes one SSRC at a time would refuse a new one), RTP time that ran
    // on through a pause, and the next sequence number. Both are named in
    // the PLAY's RTP-Info (RFC 7826 §18.45) so the client's jitter buffer
    // is seeded with the first packet's coordinates.
    let initial_seq = rtp.next_seq.next();
    let initial_rtptime = rtp.clock.now_ticks();
    let join = crate::rtsp::server::fanout::spawn_peer_fanout(
        rx,
        peer_transport,
        session.peer_cancel.clone(),
        state.cancel_token.clone(),
        rtp.ssrc,
        rtp.next_seq,
        rtp.clock,
        drop_counter.clone(),
        Arc::clone(&state.rtp_sent),
    );
    if let Role::Reader(r) = &mut session.role {
        r.playback = Playback::Playing {
            fanout: join,
            drop_counter,
        };
    }

    play_response_ok(req, &session_id, &setup_uri, initial_seq, initial_rtptime)
}

/// A 200 OK to PLAY that names the session.
fn play_ok(req: &RtspRequest, session_id: &str) -> RtspResponse {
    let mut resp = ok_response(req);
    resp.headers.insert("session".into(), session_id.into());
    resp
}

/// [`play_ok`] with the `RTP-Info` of a unicast reader's stream (RFC 2326
/// §12.33, RFC 7826 §18.45): `url` is the URI of the stream's SETUP
/// request; `seq` is the session's next sequence number and `rtptime` its
/// RTP clock, both read at PLAY.
///
/// For a PLAY that starts a fanout `initial_seq` is exact: the fanout's
/// first packet carries it. For a PLAY while playing it is the next number
/// at the moment of the answer. A packet carries the clock read when it is
/// sent, so the first one after a start carries `initial_rtptime` plus the
/// time until the mount next emits (on an idle mount, until its next push).
fn play_response_ok(
    req: &RtspRequest,
    session_id: &str,
    setup_uri: &str,
    initial_seq: u16,
    initial_rtptime: u32,
) -> RtspResponse {
    let mut resp = play_ok(req, session_id);
    resp.headers.insert(
        "rtp-info".into(),
        format!("url={setup_uri};seq={initial_seq};rtptime={initial_rtptime}"),
    );
    resp
}

/// PAUSE handler — RFC 7826 §10.6 / RFC 2326 §11.3.
///
/// Cancels the per-peer fanout task (RTP stops flowing) while keeping
/// the rest of the session state (session_id, mount_path, allocated
/// transport sockets) intact. A subsequent PLAY can re-subscribe + spawn
/// a fresh fanout task; the `peer_cancel` token is replaced after
/// cancellation since `CancellationToken` doesn't auto-reset.
///
/// A publisher session (`Role::Publisher`) answers 200 with no
/// fanout retire — PAUSE on the publisher direction has no RFC 7826
/// analogue (RECORD has no PAUSE semantics defined); we just acknowledge
/// it and keep recording state untouched, matching how `handle_setup`'s
/// publisher branch and `handle_record` otherwise ignore the reader-only
/// fanout machinery entirely.
///
/// Rejection codes:
/// - 401 Unauthorized — auth check fails.
/// - 454 Session Not Found — PAUSE before SETUP, or (refused in
///   `dispatch` before this runs) the `Session` header names another
///   session.
pub(crate) fn handle_pause(
    req: &RtspRequest,
    _state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    let Some(session_id) = session.session_id().map(str::to_owned) else {
        return error_response(req, 454, "Session Not Found");
    };
    if matches!(session.role, Role::Publisher(_)) {
        let mut resp = ok_response(req);
        resp.headers.insert("session".into(), session_id);
        return resp;
    }
    // Retire the current fanout task. The session's `peer_cancel` was
    // passed into `spawn_peer_fanout` at PLAY; cancelling it exits the
    // task at its next frame boundary. Replace with a fresh token so a
    // future PLAY can spawn anew. The handle is retired, not `abort()`ed:
    // an abort could cut an interleaved frame mid-`write_all` and the
    // 200 OK would then be written into the hole (see
    // `ServerSessionState::retire_fanout`); we don't `await` it either —
    // the dispatcher loop never blocks on the task's drain. A peer that
    // never reads defers that boundary exit indefinitely (the task stays
    // parked in its frame write, holding the writer); the session's Drop
    // aborts retired fanouts and is the backstop for that case.
    session.retire_fanout_and_rearm();
    if let Role::Reader(r) = &mut session.role {
        r.playback = Playback::Paused;
    }

    let mut resp = ok_response(req);
    resp.headers.insert("session".into(), session_id);
    resp
}

/// TEARDOWN handler — RFC 7826 §10.7 / RFC 2326 §11.4.
///
/// Cancels the fanout task and clears all session state. The per-session
/// dispatcher in `session.rs` observes the 200 OK + TEARDOWN method
/// and closes the TCP cleanly. Always returns 200 OK once it runs, so the
/// client gets a clean ack — even if no SETUP ever happened, TEARDOWN is
/// idempotent in the sense that "session is gone" is the same observable
/// either way.
///
/// Rejection codes:
/// - 401 Unauthorized — auth check fails.
/// - 454 Session Not Found — refused in `dispatch` before this runs: the
///   `Session` header names another session (a TEARDOWN without one is
///   answered 200).
pub(crate) fn handle_teardown(
    req: &RtspRequest,
    _state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    let session_id = session.session_id().unwrap_or_default().to_owned();
    // Retire the reader's fanout and end a publisher — `PublishSession::end`
    // flushes the adapter, cancels any UDP ingest tasks, and frees the
    // mount's publisher slot (bumping its generation) so a fresh ANNOUNCE can
    // claim it right away. The fanout is retired, not `abort()`ed: the 200 OK
    // is written on the same connection before FIN and must not land inside a
    // half-written interleaved frame (see `ServerSessionState::retire_fanout`).
    // The session task closes the TCP after observing the 200 OK + TEARDOWN.
    session.end_role();

    let mut resp = ok_response(req);
    if !session_id.is_empty() {
        resp.headers.insert("session".into(), session_id);
    }
    resp
}

/// GET_PARAMETER handler — a 200 OK naming the connection's session, if it
/// has one (used by client-initiated keepalive pings). A request whose
/// `Session` names another session was refused in `dispatch`.
#[allow(unused_variables)]
pub(crate) fn handle_get_parameter(
    req: &RtspRequest,
    state: &Arc<ServerState>,
    session: &mut ServerSessionState,
) -> RtspResponse {
    let mut resp = ok_response(req);
    if let Some(sid) = session.session_id() {
        resp.headers.insert("session".into(), sid.to_owned());
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtsp::message::RtspMethod;
    use crate::url::RtspVersion;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn make_req(method: RtspMethod, uri: &str) -> RtspRequest {
        let mut headers = HashMap::new();
        headers.insert("cseq".into(), "1".into());
        RtspRequest {
            method,
            uri: uri.into(),
            version: RtspVersion::V1_0,
            headers,
            body: Bytes::new(),
        }
    }

    #[test]
    fn options_response_lists_public_methods() {
        let state = crate::rtsp::server::test_state();
        let req = make_req(RtspMethod::Options, "rtsp://127.0.0.1:8554/*");
        let resp = handle_options(&req, &state);
        assert_eq!(resp.status, 200);
        let public = resp.headers.get("public").unwrap();
        for m in [
            "OPTIONS",
            "DESCRIBE",
            "ANNOUNCE",
            "SETUP",
            "PLAY",
            "RECORD",
            "PAUSE",
            "TEARDOWN",
            "GET_PARAMETER",
        ] {
            assert!(public.contains(m), "missing method {m} in Public header");
        }
    }

    #[test]
    fn options_response_includes_cseq_and_server() {
        let state = crate::rtsp::server::test_state();
        let req = make_req(RtspMethod::Options, "rtsp://127.0.0.1:8554/");
        let resp = handle_options(&req, &state);
        assert_eq!(resp.headers.get("cseq").map(String::as_str), Some("1"));
        assert!(
            resp.headers
                .get("server")
                .map(|s| s.starts_with("tst-rtp/"))
                .unwrap_or(false)
        );
    }

    #[test]
    fn describe_unknown_mount_returns_404() {
        let state = crate::rtsp::server::test_state();
        let req = make_req(RtspMethod::Describe, "rtsp://127.0.0.1:8554/nope");
        let mut session = ServerSessionState::new();
        let resp = handle_describe(&req, &state, &mut session);
        assert_eq!(resp.status, 404);
    }

    #[test]
    fn describe_with_auth_required_returns_401_when_no_authorization() {
        use secrecy::SecretString;
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.auth_digest_md5("tst", "admin", SecretString::new("secret".into()));
        let state = crate::rtsp::server::test_state_with(builder);
        let req = make_req(RtspMethod::Describe, "rtsp://127.0.0.1:8554/live");
        let mut session = ServerSessionState::new();
        let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
        assert_eq!(resp.status, 401);
        let www_auth = resp.headers.get("www-authenticate").unwrap();
        assert!(www_auth.starts_with("Digest"));
        assert!(www_auth.contains("realm=\"tst\""));
    }

    #[test]
    fn quoted_realm_401_encodes_one_escaped_www_authenticate_line() {
        use secrecy::SecretString;
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.auth_digest_md5("ts \"q\"", "admin", SecretString::new("secret".into()));
        let state = crate::rtsp::server::test_state_with(builder);
        let req = make_req(RtspMethod::Describe, "rtsp://127.0.0.1:8554/live");
        let mut session = ServerSessionState::new();
        let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
        assert_eq!(resp.status, 401);
        let wire = String::from_utf8(resp.encode().to_vec()).unwrap();
        let lines: Vec<&str> = wire
            .lines()
            .filter(|l| l.to_ascii_lowercase().starts_with("www-authenticate:"))
            .collect();
        assert_eq!(lines.len(), 1, "{wire}");
        assert!(lines[0].contains(r#"realm="ts \"q\"""#), "{}", lines[0]);
    }

    #[test]
    fn a_401_carries_the_challenge_its_request_was_checked_under() {
        use crate::rtsp::server::mount_rules::{MountCredential, MountPolicy, MountRule};
        use secrecy::SecretString;
        let state = crate::rtsp::server::test_state();
        state
            .mount_rules
            .set(
                "/live",
                MountRule::both(MountPolicy::Require(vec![MountCredential::new(
                    "viewer",
                    SecretString::new("pw".into()),
                )])),
            )
            .unwrap();
        let (reached, go_on) = state.mount_rules.arm_challenge_pause();
        let request = {
            let state = state.clone();
            std::thread::spawn(move || {
                let req = make_req(RtspMethod::Describe, "rtsp://127.0.0.1:8554/live");
                let mut session = ServerSessionState::new();
                crate::rtsp::server::session::dispatch(&req, &state, &mut session)
            })
        };
        reached
            .recv_timeout(tst_test_helpers::timing::scaled(
                std::time::Duration::from_secs(10),
            ))
            .expect("the request reached the point between its check and its 401");
        // The operator changes the challenge after the request was checked
        // under the table's Digest pair and before its 401 is built.
        state
            .mount_rules
            .set_challenge(AuthScheme::Basic, "lab")
            .unwrap();
        go_on.send(()).unwrap();
        let resp = request.join().unwrap();
        assert_eq!(resp.status, 401);
        let www = &resp.headers["www-authenticate"];
        assert!(
            www.starts_with("Digest") && www.contains(r#"realm="tstrans""#),
            "the 401 offered a challenge its request was not checked under: {www}"
        );
    }

    /// A Digest MD5 answer for `user:password` to the table's default
    /// challenge (realm `tstrans`) under `nonce`.
    fn digest_answer(user: &str, password: &str, method: &str, uri: &str, nonce: &str) -> String {
        use crate::rtsp::digest::{Algo, ha1, response};
        use secrecy::SecretString;
        let ha1 = ha1(
            Algo::Md5,
            user,
            "tstrans",
            &SecretString::new(password.into()),
        );
        let resp = response(
            Algo::Md5,
            &ha1,
            method,
            uri,
            nonce,
            "00000001",
            "cafe",
            "auth",
        );
        format!(
            "Digest username=\"{user}\", realm=\"tstrans\", nonce=\"{nonce}\", uri=\"{uri}\", \
             response=\"{resp}\", algorithm=MD5, qop=auth, nc=00000001, cnonce=\"cafe\""
        )
    }

    #[test]
    fn a_refused_credential_counts_on_its_rule_and_a_bare_challenge_does_not() {
        use crate::rtsp::server::mount_rules::{
            MountCredential, MountPolicy, MountRule, MountRuleAuthFailures, RefuseStatus,
        };
        use secrecy::SecretString;
        let state = crate::rtsp::server::test_state();
        let rules = &state.mount_rules;
        rules
            .set(
                "/live",
                MountRule::both(MountPolicy::Require(vec![MountCredential::new(
                    "viewer",
                    SecretString::new("pw".into()),
                )])),
            )
            .unwrap();
        rules
            .set(
                "/refused",
                MountRule::both(MountPolicy::Refuse(RefuseStatus::Forbidden)),
            )
            .unwrap();
        let uri = "rtsp://127.0.0.1:8554/live";
        // (what, method, the Authorization header given the session's nonce,
        // the status, the counts of /live after it).
        type Header = fn(&str) -> Option<String>;
        type Row = (&'static str, RtspMethod, Header, u16, (u64, u64));
        let rows: [Row; 9] = [
            ("no header", RtspMethod::Describe, |_| None, 401, (0, 0)),
            (
                "a stale nonce",
                RtspMethod::Describe,
                |_| {
                    Some(digest_answer(
                        "viewer",
                        "pw",
                        "DESCRIBE",
                        "rtsp://127.0.0.1:8554/live",
                        "not-this-sessions",
                    ))
                },
                401,
                (0, 0),
            ),
            (
                "a wrong password",
                RtspMethod::Describe,
                |n| {
                    Some(digest_answer(
                        "viewer",
                        "nope",
                        "DESCRIBE",
                        "rtsp://127.0.0.1:8554/live",
                        n,
                    ))
                },
                401,
                (0, 1),
            ),
            (
                "an unknown user",
                RtspMethod::Describe,
                |n| {
                    Some(digest_answer(
                        "nobody",
                        "pw",
                        "DESCRIBE",
                        "rtsp://127.0.0.1:8554/live",
                        n,
                    ))
                },
                401,
                (0, 2),
            ),
            (
                // The verifier reads a Digest header without this
                // connection's nonce as stale, whatever else it holds.
                "a Digest header without a nonce",
                RtspMethod::Describe,
                |_| Some("Digest garbage".into()),
                401,
                (0, 2),
            ),
            (
                "a malformed header",
                RtspMethod::Describe,
                |n| {
                    Some(format!(
                        "Digest username=\"viewer\", realm=\"tstrans\", nonce=\"{n}\""
                    ))
                },
                401,
                (0, 3),
            ),
            (
                "the wrong scheme",
                RtspMethod::Describe,
                |_| Some("Basic dmlld2VyOnB3".into()),
                401,
                (0, 4),
            ),
            (
                "a wrong password on ANNOUNCE",
                RtspMethod::Announce,
                |n| {
                    Some(digest_answer(
                        "viewer",
                        "nope",
                        "ANNOUNCE",
                        "rtsp://127.0.0.1:8554/live",
                        n,
                    ))
                },
                401,
                (1, 4),
            ),
            (
                "the right credential",
                RtspMethod::Describe,
                |n| {
                    Some(digest_answer(
                        "viewer",
                        "pw",
                        "DESCRIBE",
                        "rtsp://127.0.0.1:8554/live",
                        n,
                    ))
                },
                // Admitted: the handler answers for a path with no mount.
                404,
                (1, 4),
            ),
        ];
        for (what, method, header, status, (publish, read)) in rows {
            let mut session = ServerSessionState::new();
            let mut req = make_req(method, uri);
            if let Some(h) = header(&session.auth_nonce) {
                req.headers.insert("authorization".into(), h);
            }
            let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
            assert_eq!(resp.status, status, "{what}");
            let want = MountRuleAuthFailures { publish, read };
            assert_eq!(rules.auth_failures("/live"), Some(want), "{what}");
        }
        let mut session = ServerSessionState::new();
        let mut req = make_req(RtspMethod::Describe, "rtsp://127.0.0.1:8554/refused");
        req.headers
            .insert("authorization".into(), "Basic dmlld2VyOnB3".into());
        let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
        assert_eq!(resp.status, 403, "a Refuse rule");
        assert_eq!(
            rules.auth_failures("/refused"),
            Some(MountRuleAuthFailures::default())
        );
        assert_eq!(
            rules.default_auth_failures(),
            MountRuleAuthFailures::default()
        );

        // An honest client's answer computed for the realm in force before
        // `set_challenge` changed it is a refused credential too.
        rules.set_challenge(AuthScheme::DigestMd5, "other").unwrap();
        let mut session = ServerSessionState::new();
        let mut req = make_req(RtspMethod::Describe, uri);
        let answer = digest_answer("viewer", "pw", "DESCRIBE", uri, &session.auth_nonce);
        req.headers.insert("authorization".into(), answer);
        let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
        assert_eq!(resp.status, 401, "an answer for the old realm");
        assert_eq!(
            rules.auth_failures("/live"),
            Some(MountRuleAuthFailures {
                publish: 1,
                read: 5
            }),
            "an answer for the old realm"
        );
    }

    /// The whole challenge of a 401, by what the request's `Authorization`
    /// header held. A Digest header that does not carry the connection's
    /// nonce is offered a new nonce with `stale=true`, in the same text
    /// whatever else it holds (the nonce is checked before the user is
    /// looked up), so `stale` tells a peer nothing about a user name or a
    /// password. Every other 401 keeps the connection's nonce and carries no
    /// `stale` parameter.
    #[test]
    fn only_an_answer_under_another_nonce_is_challenged_with_stale_true() {
        use crate::rtsp::server::mount_rules::{MountCredential, MountPolicy, MountRule};
        use secrecy::SecretString;
        const URI: &str = "rtsp://127.0.0.1:8554/live";
        const OTHER: &str = "not-this-sessions";
        let state = crate::rtsp::server::test_state();
        state
            .mount_rules
            .set(
                "/live",
                MountRule::both(MountPolicy::Require(vec![MountCredential::new(
                    "viewer",
                    SecretString::new("pw".into()),
                )])),
            )
            .unwrap();
        // (what, method, the Authorization header given the session's nonce,
        // whether the 401 is the stale one).
        type Header = fn(&str) -> Option<String>;
        let rows: [(&str, RtspMethod, Header, bool); 13] = [
            ("no header", RtspMethod::Describe, |_| None, false),
            (
                "another nonce, the right password",
                RtspMethod::Describe,
                |_| Some(digest_answer("viewer", "pw", "DESCRIBE", URI, OTHER)),
                true,
            ),
            (
                "another nonce, a wrong password",
                RtspMethod::Describe,
                |_| Some(digest_answer("viewer", "nope", "DESCRIBE", URI, OTHER)),
                true,
            ),
            (
                "another nonce, an unlisted user",
                RtspMethod::Describe,
                |_| Some(digest_answer("nobody", "pw", "DESCRIBE", URI, OTHER)),
                true,
            ),
            (
                "another nonce in a malformed header",
                RtspMethod::Describe,
                |_| {
                    Some(format!(
                        "Digest username=\"viewer\", nonce=\"{OTHER}\", nc=zz"
                    ))
                },
                true,
            ),
            (
                "another nonce and another realm",
                RtspMethod::Describe,
                |_| Some(format!("Digest realm=\"elsewhere\", nonce=\"{OTHER}\"")),
                true,
            ),
            (
                "a Digest header without a nonce",
                RtspMethod::Describe,
                |_| Some("Digest garbage".into()),
                true,
            ),
            (
                "another nonce on ANNOUNCE",
                RtspMethod::Announce,
                |_| Some(digest_answer("viewer", "pw", "ANNOUNCE", URI, OTHER)),
                true,
            ),
            (
                "the nonce, a wrong password",
                RtspMethod::Describe,
                |n| Some(digest_answer("viewer", "nope", "DESCRIBE", URI, n)),
                false,
            ),
            (
                "the nonce, an unlisted user",
                RtspMethod::Describe,
                |n| Some(digest_answer("nobody", "pw", "DESCRIBE", URI, n)),
                false,
            ),
            (
                "the nonce in a malformed header",
                RtspMethod::Describe,
                |n| Some(format!("Digest username=\"viewer\", nonce=\"{n}\", nc=zz")),
                false,
            ),
            (
                "the nonce, a wrong password on ANNOUNCE",
                RtspMethod::Announce,
                |n| Some(digest_answer("viewer", "nope", "ANNOUNCE", URI, n)),
                false,
            ),
            (
                "a Basic header",
                RtspMethod::Describe,
                |_| Some("Basic dmlld2VyOnB3".into()),
                false,
            ),
        ];
        for (what, method, header, stale) in rows {
            let mut session = ServerSessionState::new();
            let issued = session.auth_nonce.clone();
            let mut req = make_req(method, URI);
            if let Some(h) = header(&issued) {
                req.headers.insert("authorization".into(), h);
            }
            let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
            assert_eq!(resp.status, 401, "{what}");
            let now = &session.auth_nonce;
            let want = if stale {
                assert_ne!(now, &issued, "{what}: the nonce was not replaced");
                format!(
                    "Digest realm=\"tstrans\", nonce=\"{now}\", algorithm=MD5, qop=\"auth\", stale=true"
                )
            } else {
                assert_eq!(now, &issued, "{what}: the nonce was replaced");
                format!("Digest realm=\"tstrans\", nonce=\"{now}\", algorithm=MD5, qop=\"auth\"")
            };
            assert_eq!(resp.headers["www-authenticate"], want, "{what}");
        }

        // A nonce count replayed under the connection's own nonce is a
        // refused answer, not a stale one.
        let mut session = ServerSessionState::new();
        let issued = session.auth_nonce.clone();
        let mut req = make_req(RtspMethod::Describe, URI);
        req.headers.insert(
            "authorization".into(),
            digest_answer("viewer", "pw", "DESCRIBE", URI, &issued),
        );
        let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
        assert_eq!(resp.status, 404, "admitted; no such mount");
        let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
        assert_eq!(resp.status, 401, "the replayed count");
        assert_eq!(
            resp.headers["www-authenticate"],
            format!("Digest realm=\"tstrans\", nonce=\"{issued}\", algorithm=MD5, qop=\"auth\""),
            "the replayed count"
        );

        // The server's own credential under SHA-256, on a server that also
        // takes answers without `qop`: the stale challenge is the ordinary
        // one of that server plus `stale=true`, for every gated method.
        let mut builder =
            crate::rtsp::server::builder::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.auth_digest_sha256("lab", "admin", SecretString::new("secret".into()));
        builder.accept_digest_without_qop(true);
        let state = crate::rtsp::server::test_state_with(builder);
        for method in [
            RtspMethod::Describe,
            RtspMethod::Announce,
            RtspMethod::Setup,
            RtspMethod::Play,
            RtspMethod::Record,
            RtspMethod::Pause,
            RtspMethod::Teardown,
        ] {
            let mut session = ServerSessionState::new();
            let issued = session.auth_nonce.clone();
            let mut req = make_req(method, URI);
            let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
            assert_eq!(
                resp.headers["www-authenticate"],
                format!(
                    "Digest realm=\"lab\", nonce=\"{issued}\", algorithm=SHA-256, qop=\"auth\""
                ),
                "{method:?}: the first challenge"
            );
            // The RFC 2069 form: no `qop`, `nc` or `cnonce`.
            req.headers.insert(
                "authorization".into(),
                format!(
                    "Digest username=\"admin\", realm=\"lab\", nonce=\"{OTHER}\", uri=\"{URI}\", \
                     response=\"00\""
                ),
            );
            let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
            assert_eq!(resp.status, 401, "{method:?}");
            assert_ne!(session.auth_nonce, issued, "{method:?}");
            assert_eq!(
                resp.headers["www-authenticate"],
                format!(
                    "Digest realm=\"lab\", nonce=\"{}\", algorithm=SHA-256, qop=\"auth\", stale=true",
                    session.auth_nonce
                ),
                "{method:?}: an answer under another nonce"
            );
        }
    }

    #[test]
    fn refused_credentials_on_invented_paths_allocate_nothing() {
        use crate::rtsp::server::mount_rules::{MountCredential, MountPolicy, MountRule};
        use secrecy::SecretString;
        let state = crate::rtsp::server::test_state();
        let rules = &state.mount_rules;
        rules
            .set_default(MountRule::both(MountPolicy::Require(vec![
                MountCredential::new("viewer", SecretString::new("pw".into())),
            ])))
            .unwrap();
        for i in 0..1000 {
            let mut session = ServerSessionState::new();
            let mut req = make_req(RtspMethod::Describe, &format!("rtsp://127.0.0.1:8554/p{i}"));
            req.headers
                .insert("authorization".into(), "Basic Zm9vOmJhcg==".into());
            let resp = crate::rtsp::server::session::dispatch(&req, &state, &mut session);
            assert_eq!(resp.status, 401);
        }
        assert_eq!(rules.len(), 0);
        assert_eq!(rules.auth_failures("/p7"), None);
        assert_eq!(rules.default_auth_failures().read, 1000);
        assert_eq!(rules.default_auth_failures().publish, 0);
    }

    #[test]
    fn error_response_includes_cseq_and_server() {
        let req = make_req(RtspMethod::Options, "/");
        let resp = error_response(&req, 404, "Not Found");
        assert_eq!(resp.status, 404);
        assert_eq!(resp.reason, "Not Found");
        assert_eq!(resp.headers.get("cseq").map(String::as_str), Some("1"));
        assert!(resp.headers.contains_key("server"));
    }

    // ── DESCRIBE Content-Base test ───────────────────────────────────────

    /// The DESCRIBE reply's `Content-Base`, which a client resolves the
    /// description's `a=control` URIs against (RFC 2326 C.1.1), is the
    /// mount under the scheme and host of an absolute request URI, with
    /// exactly one trailing `/`: no query (against `…/live?x=1/` a control
    /// resolves off the mount or inside the query), no userinfo (RFC 7826
    /// §20.2.1's `rtsp-URI` has none), no control segment.
    #[test]
    fn describe_response_includes_content_base_with_trailing_slash() {
        let state = make_state_with_mount();
        for (uri, base) in [
            ("rtsp://127.0.0.1:8554/live", "rtsp://127.0.0.1:8554/live/"),
            (
                "rtsp://127.0.0.1:8554/live?x=1",
                "rtsp://127.0.0.1:8554/live/",
            ),
            (
                "rtsp://127.0.0.1:8554/live/?x=1/y",
                "rtsp://127.0.0.1:8554/live/",
            ),
            (
                "rtsp://viewer:pw@cam.example:554/live",
                "rtsp://cam.example:554/live/",
            ),
            (
                "rtsp://[2001:db8::1]:554/live",
                "rtsp://[2001:db8::1]:554/live/",
            ),
            ("rtsps://cam.example/live", "rtsps://cam.example/live/"),
            (
                "rtsp://cam.example/live/trackID=0",
                "rtsp://cam.example/live/",
            ),
        ] {
            let req = make_req(RtspMethod::Describe, uri);
            let mut session = ServerSessionState::new();
            let resp = handle_describe(&req, &state, &mut session);
            assert_eq!(resp.status, 200, "{uri}");
            assert_eq!(
                resp.headers.get("content-base").map(String::as_str),
                Some(base),
                "{uri}"
            );
        }
    }

    /// A relative request URI, or an absolute one without a host, gives a
    /// `Content-Base` under the server's scheme and the address the request
    /// arrived on: canonical (an IPv4 client of a dual-stack listener reads
    /// IPv4), an IPv6 one bracketed and without its zone.
    #[test]
    fn describe_content_base_of_a_relative_uri_names_the_connections_address() {
        let state = make_state_with_mount();
        for uri in ["/live", "/live?x=1", "rtsp:///live"] {
            let req = make_req(RtspMethod::Describe, uri);
            let resp = handle_describe(&req, &state, &mut ServerSessionState::new());
            assert_eq!(
                resp.headers.get("content-base").map(String::as_str),
                Some("rtsp://127.0.0.1:8554/live/"),
                "{uri}"
            );
        }
        let scoped = std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 8554, 0, 3);
        for (local, base) in [
            ("[::1]:8554".parse().unwrap(), "rtsp://[::1]:8554/live/"),
            (
                "[::ffff:192.0.2.7]:8554".parse().unwrap(),
                "rtsp://192.0.2.7:8554/live/",
            ),
            (SocketAddr::V6(scoped), "rtsp://[fe80::1]:8554/live/"),
        ] {
            let mut session = ServerSessionState::new();
            session.local_addr = Some(local);
            let req = make_req(RtspMethod::Describe, "/live");
            let resp = handle_describe(&req, &state, &mut session);
            assert_eq!(
                resp.headers.get("content-base").map(String::as_str),
                Some(base),
                "{local}"
            );
        }
        let tls = crate::rtsp::server::test_state_with(
            crate::rtsp::server::RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap(),
        );
        let live = MountState::new(
            "/live",
            MountKind::Unicast,
            test_muxer_cfg(),
            256,
            tls.ended(),
        )
        .expect("mount state constructs");
        tls.mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Local(live));
        let req = make_req(RtspMethod::Describe, "/live");
        let resp = handle_describe(&req, &tls, &mut ServerSessionState::new());
        assert_eq!(
            resp.headers.get("content-base").map(String::as_str),
            Some("rtsps://127.0.0.1:8554/live/"),
        );
    }

    /// Every 200 OK carries exactly the request's CSeq, our Server header and
    /// the method's own headers, says "OK", and echoes the request version.
    #[test]
    fn ok_responses_carry_exactly_their_headers() {
        use crate::rtsp::message::RtspResponse;
        fn keys(r: &RtspResponse) -> Vec<&str> {
            let mut k: Vec<&str> = r.headers.keys().map(String::as_str).collect();
            k.sort_unstable();
            k
        }
        let state = crate::rtsp::server::test_state();
        let mut session = ServerSessionState::new();

        let opt = handle_options(&make_req(RtspMethod::Options, "/"), &state);
        assert_eq!(keys(&opt), ["cseq", "public", "server"]);

        // GET_PARAMETER names the connection's session, never the request's.
        let mut gp_req = make_req(RtspMethod::GetParameter, "/");
        gp_req.headers.insert("session".into(), "abc".into());
        let gp_idle = handle_get_parameter(&gp_req, &state, &mut session);
        assert_eq!(keys(&gp_idle), ["cseq", "server"]);
        let mut reader = ServerSessionState::new();
        reader.set_role(Role::Reader(ReaderSession {
            session_id: "sid".into(),
            mount_path: "/live".into(),
            mount: crate::rtsp::server::mount::MountIdentity::none(),
            setup_uri: String::new(),
            transport: ReaderTransport::Multicast,
            playback: Playback::Ready,
            rtp: crate::rtsp::server::session::ReaderRtp::new(),
        }));
        let gp = handle_get_parameter(
            &make_req(RtspMethod::GetParameter, "/"),
            &state,
            &mut reader,
        );
        assert_eq!(keys(&gp), ["cseq", "server", "session"]);
        assert_eq!(gp.headers["session"], "sid");

        let td = handle_teardown(&make_req(RtspMethod::Teardown, "/"), &state, &mut session);
        assert_eq!(keys(&td), ["cseq", "server"]);

        let with_mount = make_state_with_mount();
        let d = handle_describe(
            &make_req(RtspMethod::Describe, "rtsp://127.0.0.1:8554/live"),
            &with_mount,
            &mut ServerSessionState::new(),
        );
        assert_eq!(
            keys(&d),
            [
                "content-base",
                "content-length",
                "content-type",
                "cseq",
                "server"
            ]
        );
        assert_eq!(d.headers["content-length"], d.body.len().to_string());

        let play_req = make_req(RtspMethod::Play, "rtsp://h/live");
        let play = play_response_ok(&play_req, "sid", "rtsp://h/live/trackID=0", 7, 9);
        assert_eq!(keys(&play), ["cseq", "rtp-info", "server", "session"]);
        assert_eq!(play.headers["session"], "sid");
        assert_eq!(
            play.headers["rtp-info"],
            "url=rtsp://h/live/trackID=0;seq=7;rtptime=9"
        );
        // A multicast reader's PLAY names no RTP-Info.
        let multicast_play = play_ok(&play_req, "sid");
        assert_eq!(keys(&multicast_play), ["cseq", "server", "session"]);

        for r in [&opt, &gp_idle, &gp, &td, &d, &play, &multicast_play] {
            assert_eq!((r.status, r.reason.as_str()), (200, "OK"));
            assert_eq!(r.version, RtspVersion::V1_0);
            assert_eq!(r.headers["cseq"], "1");
            assert_eq!(r.headers["server"], server_header());
        }
    }

    /// A mount at the root has the bare origin and its `/` as base.
    #[test]
    fn content_base_of_the_root_mount_is_the_origin_and_a_slash() {
        let local = "127.0.0.1:8554".parse().unwrap();
        assert_eq!(
            content_base("rtsp://h:1/", "/", false, local),
            "rtsp://h:1/"
        );
        assert_eq!(
            content_base("/", "/", true, local),
            "rtsps://127.0.0.1:8554/"
        );
    }

    /// A URI's scheme is read in any case (RFC 7826 §20.2.1, RFC 3986
    /// §3.1): an absolute request URI spelt `RTSP://` or `Rtsps://` gives
    /// the base its own origin, not the address the request arrived on.
    #[test]
    fn content_base_reads_the_scheme_in_any_case() {
        let local = "127.0.0.1:8554".parse().unwrap();
        for (uri, tls) in [("RTSP://h:1/live", false), ("Rtsps://h:1/live", true)] {
            let base = content_base(uri, "/live", tls, local);
            assert!(
                base.to_ascii_lowercase().ends_with("://h:1/live/"),
                "{uri}: {base}"
            );
        }
    }

    /// Content-Base idempotency: a request URI that already ends with `/`
    /// (or with several) resolves to the same mount as the slash-free form,
    /// and the reply's Content-Base has exactly one trailing slash, not `//`.
    #[test]
    fn describe_content_base_no_double_slash_when_uri_already_has_trailing_slash() {
        let state = make_state_with_mount();
        for uri in [
            "rtsp://127.0.0.1:8554/live",
            "rtsp://127.0.0.1:8554/live/",
            "rtsp://127.0.0.1:8554/live//",
            "/live/",
        ] {
            let req = make_req(RtspMethod::Describe, uri);
            let resp = handle_describe(&req, &state, &mut ServerSessionState::new());
            assert_eq!(resp.status, 200, "{uri}");
            assert_eq!(
                resp.headers.get("content-base").map(String::as_str),
                Some("rtsp://127.0.0.1:8554/live/"),
                "{uri}"
            );
        }
    }

    // ── SETUP handler tests ───────────────────────────────────────────────

    use crate::rtsp::server::mount::{MountEntry, MountKind, MountState};
    use crate::rtsp::server::test_muxer_cfg;

    fn make_state_with_mount() -> Arc<ServerState> {
        let state = crate::rtsp::server::test_state();
        let mount_state = MountState::new(
            "/live",
            MountKind::Unicast,
            test_muxer_cfg(),
            256,
            state.ended(),
        )
        .expect("mount state constructs");
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Local(mount_state));
        state
    }

    fn make_state_with_multicast_mount() -> Arc<ServerState> {
        make_state_with_multicast_mount_at_port(5004)
    }

    fn make_state_with_multicast_mount_at_port(group_port: u16) -> Arc<ServerState> {
        let state = crate::rtsp::server::test_state();
        let mount_state = MountState::new(
            "/mc",
            MountKind::Multicast {
                group: format!("239.0.0.1:{group_port}").parse().unwrap(),
                ttl: 4,
                iface: None,
            },
            test_muxer_cfg(),
            256,
            state.ended(),
        )
        .expect("multicast mount state constructs");
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/mc".into(), MountEntry::Local(mount_state));
        state
    }

    #[test]
    fn setup_with_no_transport_header_returns_400() {
        let state = make_state_with_mount();
        let req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        // No Transport header.
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 400);
    }

    /// `tokio::net::UdpSocket::from_std` requires a tokio reactor in
    /// scope, so the UDP-path SETUP test runs under a #[tokio::test].
    #[tokio::test]
    async fn setup_with_udp_transport_returns_200_with_server_port() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=5004-5005".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        assert!(resp.headers.contains_key("session"));
        let transport_resp = resp.headers.get("transport").unwrap();
        assert!(
            transport_resp.contains("server_port="),
            "transport missing server_port: {transport_resp}"
        );
        assert!(
            transport_resp.contains("client_port=5004-5005"),
            "transport missing client_port echo: {transport_resp}"
        );
        assert!(session.session_id().is_some());
        assert!(matches!(
            &session.role,
            Role::Reader(ReaderSession {
                transport: ReaderTransport::Udp { .. },
                ..
            })
        ));
        assert_eq!(session.mount_path(), Some("/live"));
    }

    /// The local addresses of the UDP pair a reader's SETUP bound.
    fn udp_pair_addrs(session: &ServerSessionState) -> (SocketAddr, SocketAddr) {
        match &session.role {
            Role::Reader(ReaderSession {
                transport: ReaderTransport::Udp { sockets, .. },
                ..
            }) => (
                sockets.0.local_addr().unwrap(),
                sockets.1.local_addr().unwrap(),
            ),
            _ => panic!("not a UDP reader"),
        }
    }

    /// A UDP SETUP of `/live` on a connection whose local address is
    /// `connection`, on a server whose listener is bound on `listener`.
    fn udp_setup_on(listener: &str, connection: &str) -> ServerSessionState {
        let state = make_state_with_mount();
        *state.local_addr.lock().unwrap() = Some(listener.parse().unwrap());
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=5004-5005".into(),
        );
        let mut session = ServerSessionState::new();
        session.local_addr = Some(connection.parse().unwrap());
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        session
    }

    /// A UDP reader's pair is bound on the address its connection has, not
    /// on the listener's: on a wildcard listener the reader's media then
    /// leaves from the address the reader dialled.
    #[tokio::test]
    async fn a_udp_readers_pair_is_bound_on_its_connections_address() {
        let session = udp_setup_on("0.0.0.0:8554", "127.0.0.1:8554");
        let (rtp, rtcp) = udp_pair_addrs(&session);
        assert_eq!(rtp.ip(), std::net::IpAddr::from([127, 0, 0, 1]), "RTP");
        assert_eq!(rtcp.ip(), rtp.ip(), "RTCP");
        assert_eq!(rtp.port() % 2, 0, "the RTP port is even");
        assert_eq!(rtcp.port(), rtp.port() + 1);
    }

    /// Where the connection's address cannot be bound, the pair is bound on
    /// the listener's, as it was before. `192.0.2.1` (TEST-NET-1) is no
    /// address of this host.
    #[tokio::test]
    async fn a_udp_readers_pair_falls_back_to_the_listeners_address() {
        let session = udp_setup_on("127.0.0.1:8554", "192.0.2.1:8554");
        let (rtp, rtcp) = udp_pair_addrs(&session);
        assert_eq!(rtp.ip(), std::net::IpAddr::from([127, 0, 0, 1]), "RTP");
        assert_eq!(rtcp.ip(), rtp.ip(), "RTCP");
    }

    /// An `rtsps://` server by default, and a plain one told so, answer a
    /// SETUP that is not TCP-interleaved with 461 and set up nothing.
    #[test]
    fn setup_over_udp_is_461_where_udp_media_is_off() {
        use crate::rtsp::server::builder::RtspServerBuilder;
        let tls = RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap();
        let mut plain = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        plain.allow_udp_media(false);
        for builder in [tls, plain] {
            let state = crate::rtsp::server::test_state_with(builder);
            let mount = MountState::new(
                "/live",
                MountKind::Unicast,
                test_muxer_cfg(),
                256,
                state.ended(),
            )
            .expect("mount state constructs");
            state
                .mounts
                .lock()
                .unwrap()
                .insert("/live".into(), MountEntry::Local(mount));
            let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
            req.headers.insert(
                "transport".into(),
                "RTP/AVP;unicast;client_port=5004-5005".into(),
            );
            let mut session = ServerSessionState::new();
            let resp = handle_setup(&req, &state, &mut session);
            assert_eq!(
                (resp.status, resp.reason.as_str()),
                (461, "Unsupported Transport")
            );
            assert!(!resp.headers.contains_key("transport"));
            assert!(matches!(session.role, Role::Idle));
        }
    }

    /// A PLAY while the stream plays starts no second fanout: the reader's
    /// one subscription stays, and its task runs on.
    #[tokio::test]
    async fn a_play_while_playing_keeps_the_one_fanout() {
        let state = make_state_with_mount();
        let mut session = ServerSessionState::new();
        let mut setup = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=5004-5005".into(),
        );
        assert_eq!(handle_setup(&setup, &state, &mut session).status, 200);
        let play = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
        assert_eq!(handle_play(&play, &state, &mut session).status, 200);
        let task = |session: &ServerSessionState| match &session.role {
            Role::Reader(ReaderSession {
                playback: Playback::Playing { fanout, .. },
                ..
            }) => fanout.id(),
            _ => panic!("a playing reader"),
        };
        let first = task(&session);
        assert_eq!(handle_play(&play, &state, &mut session).status, 200);
        assert_eq!(task(&session), first);
        let fanout = state
            .mounts
            .lock()
            .unwrap()
            .get("/live")
            .unwrap()
            .fanout()
            .clone();
        assert_eq!(fanout.receiver_count(), 1);
        assert!(session.retired_fanouts.is_empty());
        let bye = make_req(RtspMethod::Teardown, "rtsp://127.0.0.1:8554/live");
        assert_eq!(handle_teardown(&bye, &state, &mut session).status, 200);
    }

    /// A PAUSE on a TCP-interleaved session must not cut the RTP frame the
    /// fanout is writing: the retired task finishes its frame (or never
    /// starts one) before the PAUSE response goes out on the same
    /// connection.
    ///
    /// The fanout is modelled by a task parked inside a `write_all`
    /// under the shared writer, having put the `$`-channel-length header
    /// and the first payload byte on the wire. A handler that
    /// `abort()`ed that task would release the mutex with 15 payload bytes
    /// still owed, and the `RTSP/1.0 200 OK` text would land where the
    /// interleaved client expects RTP payload — a framing desync on a
    /// connection the server keeps serving.
    #[tokio::test]
    async fn a_pause_preserves_an_in_progress_interleaved_frame() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        use tokio::sync::oneshot;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let mut client = client.unwrap();
        let (server, _) = accepted.unwrap();
        let (_read, write) = server.into_split();
        let writer = crate::rtsp::server::session::session_writer(write);

        let state = make_state_with_mount();
        let mut session = ServerSessionState::new();
        session.writer = Some(writer.clone());
        let mut setup = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        assert_eq!(handle_setup(&setup, &state, &mut session).status, 200);
        let Role::Reader(ReaderSession {
            transport: ReaderTransport::Interleaved { channels },
            ..
        }) = &session.role
        else {
            panic!("SETUP made an interleaved reader");
        };
        let channel = channels.0;

        let (ready_tx, ready_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let fanout_writer = writer.clone();
        session.install_test_fanout(tokio::spawn(async move {
            let mut g = fanout_writer.lock().await;
            // A 16-byte payload, suspended after its first byte.
            g.write_all(&[b'$', channel, 0, 16, 0x55]).await.unwrap();
            let _ = ready_tx.send(());
            let _ = resume_rx.await;
            g.write_all(&[0x55; 15]).await.unwrap();
        }));
        ready_rx.await.unwrap();

        let pause = make_req(RtspMethod::Pause, "rtsp://127.0.0.1:8554/live");
        let response = handle_pause(&pause, &state, &mut session);
        assert_eq!(response.status, 200);
        let _ = resume_tx.send(());

        let control = tokio::spawn(async move {
            let mut g = writer.lock().await;
            g.write_all(&response.encode()).await.unwrap();
            g.shutdown().await.unwrap();
        });
        let mut wire = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_to_end(&mut wire),
        )
        .await
        .unwrap()
        .unwrap();
        control.await.unwrap();
        assert!(wire.len() >= 20);
        assert_eq!(
            &wire[5..20],
            &[0x55; 15],
            "control response replaced the unfinished RTP payload"
        );
    }

    /// Model of a fanout parked inside an interleaved frame write on a
    /// peer that never reads: it holds the session's shared writer and
    /// never reaches its cancel check. Resolves `ready` once it holds the
    /// lock; sets `ended` when the task is dropped (aborted).
    fn parked_fanout(
        writer: crate::rtsp::server::session::SessionWriter,
        ready: tokio::sync::oneshot::Sender<()>,
        ended: std::sync::Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<()> {
        struct Flag(std::sync::Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        tokio::spawn(async move {
            let _flag = Flag(ended);
            let _g = writer.lock().await;
            let _ = ready.send(());
            std::future::pending::<()>().await;
        })
    }

    /// Set up an interleaved session whose fanout is `parked_fanout`;
    /// returns the session, the shared writer, and the parked task's
    /// `ended` flag. The client end is returned too so the TCP stays open.
    async fn session_with_parked_fanout() -> (
        Arc<ServerState>,
        ServerSessionState,
        crate::rtsp::server::session::SessionWriter,
        std::sync::Arc<AtomicBool>,
        tokio::net::TcpStream,
    ) {
        use tokio::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let (server, _) = accepted.unwrap();
        let (_read, write) = server.into_split();
        let writer = crate::rtsp::server::session::session_writer(write);

        let state = make_state_with_mount();
        let mut session = ServerSessionState::new();
        session.writer = Some(writer.clone());
        let mut setup = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        setup.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        assert_eq!(handle_setup(&setup, &state, &mut session).status, 200);

        let ended = std::sync::Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        session.install_test_fanout(parked_fanout(writer.clone(), ready_tx, ended.clone()));
        ready_rx.await.unwrap();
        (state, session, writer, ended, client.unwrap())
    }

    /// Wait (bounded) for the parked task to be ended and the writer to
    /// become lockable again — both must follow from dropping the session.
    async fn assert_parked_fanout_ended(
        writer: &crate::rtsp::server::session::SessionWriter,
        ended: &AtomicBool,
        what: &str,
    ) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while !ended.load(std::sync::atomic::Ordering::Acquire) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the fanout retired by {what} outlived the session's Drop"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let _reacquired = tokio::time::timeout(std::time::Duration::from_secs(2), writer.lock())
            .await
            .unwrap_or_else(|_| {
                panic!("the writer is still held after the {what}-retired fanout ended")
            });
    }

    /// A fanout retired by PAUSE exits at its next frame boundary, which a
    /// never-reading peer defers indefinitely; the session's Drop must end
    /// it anyway (the terminal path, FIN follows) so it never outlives the
    /// session nor keeps the writer locked.
    #[tokio::test]
    async fn dropping_a_session_ends_a_fanout_retired_by_pause() {
        let (state, mut session, writer, ended, _client) = session_with_parked_fanout().await;
        let pause = make_req(RtspMethod::Pause, "rtsp://127.0.0.1:8554/live");
        assert_eq!(handle_pause(&pause, &state, &mut session).status, 200);
        assert!(
            !ended.load(std::sync::atomic::Ordering::Acquire),
            "PAUSE must not abort a fanout mid-frame"
        );
        drop(session);
        assert_parked_fanout_ended(&writer, &ended, "PAUSE").await;
    }

    #[test]
    fn setup_with_tcp_interleaved_returns_200_with_channel_pair() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        let transport_resp = resp.headers.get("transport").unwrap();
        assert!(
            transport_resp.contains("interleaved="),
            "transport missing interleaved=: {transport_resp}"
        );
        assert!(matches!(
            &session.role,
            Role::Reader(ReaderSession {
                transport: ReaderTransport::Interleaved { .. },
                ..
            })
        ));
    }

    fn interleaved_setup_request() -> RtspRequest {
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        req
    }

    /// SETUP `/live` on `session` over TCP with `params` behind the profile:
    /// the status, and on 200 the `interleaved=` value of the reply, which
    /// is checked to be the pair the reader's session holds.
    fn setup_channels(
        state: &Arc<ServerState>,
        session: &mut ServerSessionState,
        params: &str,
    ) -> (u16, Option<String>) {
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers
            .insert("transport".into(), format!("RTP/AVP/TCP;unicast{params}"));
        let resp = handle_setup(&req, state, session);
        if resp.status != 200 {
            return (resp.status, None);
        }
        let named = resp.headers["transport"]
            .split(';')
            .find_map(|p| p.strip_prefix("interleaved="))
            .expect("the reply names the channels")
            .to_owned();
        let Role::Reader(ReaderSession {
            transport: ReaderTransport::Interleaved { channels },
            ..
        }) = &session.role
        else {
            panic!("SETUP made an interleaved reader");
        };
        assert_eq!(named, format!("{}-{}", channels.0, channels.1));
        (200, Some(named))
    }

    /// What each `interleaved=` of a reader's SETUP is answered with, each on
    /// a connection of its own, so the row before never matters.
    #[test]
    fn a_reader_is_given_the_channel_pair_it_asks_for() {
        let state = make_state_with_mount();
        for (asked, status, given) in [
            (";interleaved=0-1", 200, Some("0-1")),
            (";interleaved=0-1", 200, Some("0-1")),
            (";interleaved=6-7", 200, Some("6-7")),
            (";interleaved=1-2", 200, Some("1-2")),
            // RTCP on a channel of the client's choice (RFC 2326 §10.12).
            (";interleaved=2-9", 200, Some("2-9")),
            (";interleaved=254-255", 200, Some("254-255")),
            // One channel: RTCP takes the next one.
            (";interleaved=4", 200, Some("4-5")),
            // No pair, or one channel for both: the lowest pair.
            ("", 200, Some("0-1")),
            (";interleaved=4-4", 200, Some("0-1")),
            // Not a pair of channels.
            (";interleaved=255", 400, None),
            (";interleaved=255-256", 400, None),
            (";interleaved=300-301", 400, None),
            (";interleaved=5-4", 400, None),
        ] {
            let got = setup_channels(&state, &mut ServerSessionState::new(), asked);
            assert_eq!(got, (status, given.map(str::to_owned)), "{asked:?}");
        }
    }

    /// A reader set up again holds no pair twice: the setup it replaces gives
    /// its pair back, a refused one takes none, and more SETUPs than there
    /// are pairs never run out.
    #[test]
    fn a_reader_set_up_again_is_given_its_pair_again() {
        let state = make_state_with_mount();
        let mut session = ServerSessionState::new();
        let six = (200, Some("6-7".to_owned()));
        for round in 0..200 {
            let got = setup_channels(&state, &mut session, ";interleaved=6-7");
            assert_eq!(got, six, "round {round}");
            let got = setup_channels(&state, &mut session, ";interleaved=7-6");
            assert_eq!(got, (400, None), "round {round}");
        }
        assert_eq!(
            setup_channels(&state, &mut session, ""),
            (200, Some("0-1".to_owned()))
        );
        // A role that ended with the connection left open.
        session.end_role_keeping_the_connection();
        assert_eq!(
            setup_channels(&state, &mut session, ";interleaved=6-7"),
            six
        );
    }

    /// One message of the server on a reader's connection.
    #[derive(Debug, PartialEq)]
    enum Sent {
        Reply(u16),
        Frame {
            channel: u8,
            ssrc: u32,
            seq: u16,
            payload: Vec<u8>,
        },
    }

    /// The next message on `client`.
    async fn next_sent(client: &mut tokio::io::DuplexStream) -> Sent {
        use tokio::io::AsyncReadExt;
        let read = async {
            let mut head = vec![0u8; 4];
            client.read_exact(&mut head).await.unwrap();
            if head[0] == b'$' {
                let mut rtp = vec![0u8; usize::from(u16::from_be_bytes([head[2], head[3]]))];
                client.read_exact(&mut rtp).await.unwrap();
                return Sent::Frame {
                    channel: head[1],
                    ssrc: u32::from_be_bytes(rtp[8..12].try_into().unwrap()),
                    seq: u16::from_be_bytes([rtp[2], rtp[3]]),
                    payload: rtp[12..].to_vec(),
                };
            }
            while !head.ends_with(b"\r\n\r\n") {
                head.push(client.read_u8().await.unwrap());
            }
            let text = String::from_utf8(head).unwrap();
            Sent::Reply(text.split(' ').nth(1).unwrap().parse().unwrap())
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), read)
            .await
            .expect("a message within the deadline")
    }

    /// A reader playing `/live` over channels 6-7 of an in-memory
    /// connection, and the means to order its fanout against its requests.
    struct InterleavedReader {
        state: Arc<ServerState>,
        session: ServerSessionState,
        writer: crate::rtsp::server::session::SessionWriter,
        client: tokio::io::DuplexStream,
    }

    impl InterleavedReader {
        async fn playing() -> Self {
            let (server, client) = tokio::io::duplex(64 * 1024);
            let writer = crate::rtsp::server::session::session_writer(server);
            let mut session = ServerSessionState::new();
            session.writer = Some(writer.clone());
            let mut reader = Self {
                state: make_state_with_mount(),
                session,
                writer,
                client,
            };
            for method in [RtspMethod::Setup, RtspMethod::Play] {
                assert_eq!(reader.request(method).status, 200, "{method:?}");
            }
            reader
        }

        /// Dispatch `method` on `/live`, a SETUP asking for channels 6-7.
        fn request(&mut self, method: RtspMethod) -> RtspResponse {
            let mut req = make_req(method, "rtsp://127.0.0.1:8554/live");
            if method == RtspMethod::Setup {
                req.headers.insert(
                    "transport".into(),
                    "RTP/AVP/TCP;unicast;interleaved=6-7".into(),
                );
            }
            let resp = crate::rtsp::server::session::dispatch(&req, &self.state, &mut self.session);
            if method == RtspMethod::Setup {
                let transport = &resp.headers["transport"];
                assert!(transport.contains(";interleaved=6-7;"), "{transport}");
            }
            resp
        }

        fn read_rule(&self, policy: crate::rtsp::server::mount_rules::MountPolicy) {
            let rule = crate::rtsp::server::mount_rules::MountRule::both(policy);
            self.state.mount_rules.set("/live", rule).unwrap();
        }

        /// The session's SSRC and next sequence number.
        fn source(&self) -> (u32, u16) {
            let Role::Reader(r) = &self.session.role else {
                panic!("a reader");
            };
            (r.rtp.ssrc, r.rtp.next_seq.next())
        }

        fn push(&self, payload: &[u8]) {
            let mounts = self.state.mounts.lock().unwrap();
            let fanout = mounts["/live"].fanout();
            fanout.send(Bytes::copy_from_slice(payload)).unwrap();
        }

        /// Push `payload` and return once the fanout has taken it and waits
        /// for the writer, which the caller holds. The fanout numbers a
        /// payload right before it waits, and on this single-threaded
        /// runtime nothing runs between the two.
        async fn push_behind_the_held_writer(&self, payload: &[u8]) {
            assert!(self.writer.try_lock().is_err(), "the caller holds it");
            let (_, seq) = self.source();
            self.push(payload);
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            while self.source().1 == seq {
                assert!(tokio::time::Instant::now() < deadline, "payload not taken");
                tokio::task::yield_now().await;
            }
        }
    }

    /// A fanout that has taken a payload when its reader's role ends does not
    /// write it: the next SETUP on the connection is given the same channels,
    /// and nothing of the ended session follows its reply. The fanout may
    /// have been retired before that, by a PAUSE.
    #[tokio::test]
    async fn no_frame_of_an_ended_reader_follows_the_next_setup_on_its_channels() {
        use crate::rtsp::server::mount_rules::{MountPolicy, RefuseStatus};
        for paused in [false, true] {
            let mut reader = InterleavedReader::playing().await;
            let writer = reader.writer.clone();
            let mut held = writer.lock().await;
            reader.push_behind_the_held_writer(b"old").await;
            if paused {
                assert_eq!(reader.request(RtspMethod::Pause).status, 200);
            }
            let (old_ssrc, _) = reader.source();

            reader.read_rule(MountPolicy::Refuse(RefuseStatus::Forbidden));
            assert_eq!(reader.request(RtspMethod::Pause).status, 403);
            reader.read_rule(MountPolicy::Open);
            let setup = reader.request(RtspMethod::Setup);
            assert_eq!(setup.status, 200);
            let (ssrc, seq) = reader.source();
            assert_ne!(ssrc, old_ssrc);
            crate::rtsp::server::session::write_flushed(&mut **held, &setup.encode())
                .await
                .unwrap();
            drop(held);

            // The old fanout was first in line for the writer, so a frame of
            // its would stand before the new session's.
            assert_eq!(reader.request(RtspMethod::Play).status, 200);
            reader.push(b"new");
            assert_eq!(next_sent(&mut reader.client).await, Sent::Reply(200));
            assert_eq!(
                next_sent(&mut reader.client).await,
                Sent::Frame {
                    channel: 6,
                    ssrc,
                    seq,
                    payload: b"new".to_vec(),
                },
                "paused before the end: {paused}"
            );
        }
    }

    /// Nothing follows the reply to a TEARDOWN on a TCP-interleaved
    /// connection: neither the frame that waited for the writer nor one
    /// pushed after it.
    #[tokio::test]
    async fn no_frame_follows_the_reply_to_a_teardown() {
        use tokio::io::AsyncReadExt;
        let mut reader = InterleavedReader::playing().await;
        let writer = reader.writer.clone();
        let mut held = writer.lock().await;
        reader.push_behind_the_held_writer(b"taken").await;
        let reply = reader.request(RtspMethod::Teardown);
        assert_eq!(reply.status, 200);
        reader.push(b"late");
        crate::rtsp::server::session::write_flushed(&mut **held, &reply.encode())
            .await
            .unwrap();
        drop(held);
        assert_eq!(next_sent(&mut reader.client).await, Sent::Reply(200));

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while reader
            .session
            .retired_fanouts
            .iter()
            .any(|f| !f.is_finished())
        {
            assert!(tokio::time::Instant::now() < deadline, "never ended");
            tokio::task::yield_now().await;
        }
        // The fanout held the last other clone of the writer.
        drop((reader.session, reader.writer, writer));
        let mut rest = Vec::new();
        let read = reader.client.read_to_end(&mut rest);
        tokio::time::timeout(std::time::Duration::from_secs(10), read)
            .await
            .expect("the end of the connection within the deadline")
            .unwrap();
        assert!(rest.is_empty(), "behind the reply: {rest:02x?}");
    }

    /// A payload that waits for the writer is sent whatever the reader asks
    /// next. A fanout retired by a PAUSE still writes it: the session goes
    /// on, and the fanout of the next PLAY subscribed too late to get that
    /// payload. A PLAY while playing retires nothing, so nothing is lost.
    #[tokio::test]
    async fn a_payload_taken_before_a_pause_or_a_second_play_is_still_sent() {
        for requests in [
            &[RtspMethod::Pause, RtspMethod::Play][..],
            &[RtspMethod::Play][..],
        ] {
            let mut reader = InterleavedReader::playing().await;
            let (ssrc, seq) = reader.source();
            let writer = reader.writer.clone();
            let held = writer.lock().await;
            reader.push_behind_the_held_writer(b"before").await;
            for &method in requests {
                assert_eq!(reader.request(method).status, 200);
            }
            reader.push(b"after");
            drop(held);
            for (n, payload) in [b"before".as_slice(), b"after"].into_iter().enumerate() {
                assert_eq!(
                    next_sent(&mut reader.client).await,
                    Sent::Frame {
                        channel: 6,
                        ssrc,
                        seq: seq.wrapping_add(n as u16),
                        payload: payload.to_vec(),
                    },
                    "{requests:?}"
                );
            }
        }
    }

    fn make_state_with_publish_mount() -> Arc<ServerState> {
        let state = crate::rtsp::server::test_state();
        let mount = crate::rtsp::server::publish::mount::PublishMountState::new(
            "/live",
            256,
            Default::default(),
        );
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Publish(mount));
        state
    }

    /// The reader's end of the media of `/live`.
    enum Media {
        Interleaved(tokio::io::DuplexStream),
        Udp(Arc<tokio::net::UdpSocket>),
    }

    impl Media {
        /// The SSRC, sequence number and payload of the next RTP packet.
        async fn next(&mut self) -> (u32, u16, Vec<u8>) {
            match self {
                Media::Interleaved(client) => match next_sent(client).await {
                    Sent::Frame {
                        ssrc, seq, payload, ..
                    } => (ssrc, seq, payload),
                    reply => panic!("a frame, not {reply:?}"),
                },
                Media::Udp(socket) => {
                    let mut rtp = [0u8; 2048];
                    let read = socket.recv(&mut rtp);
                    let n = tokio::time::timeout(std::time::Duration::from_secs(10), read)
                        .await
                        .expect("a packet within the deadline")
                        .unwrap();
                    (
                        u32::from_be_bytes(rtp[8..12].try_into().unwrap()),
                        u16::from_be_bytes([rtp[2], rtp[3]]),
                        rtp[12..n].to_vec(),
                    )
                }
            }
        }
    }

    /// A reader of `/live` after its SETUP, over UDP or TCP-interleaved.
    fn ready_reader(state: &Arc<ServerState>, udp: bool) -> (ServerSessionState, Media) {
        let mut session = ServerSessionState::new();
        session.peer_addr = "127.0.0.1:0".parse().unwrap();
        let mut setup = interleaved_setup_request();
        let media = if udp {
            let (rtp, _rtcp, port) = bind_server_udp_pair([127, 0, 0, 1].into()).unwrap();
            setup.headers.insert(
                "transport".into(),
                format!("RTP/AVP;unicast;client_port={port}-{}", port + 1),
            );
            Media::Udp(rtp)
        } else {
            let (server, client) = tokio::io::duplex(64 * 1024);
            session.writer = Some(crate::rtsp::server::session::session_writer(server));
            Media::Interleaved(client)
        };
        assert_eq!(handle_setup(&setup, state, &mut session).status, 200);
        (session, media)
    }

    /// A PLAY while the stream plays only answers (RFC 2326 §10.5): what the
    /// fanout has not taken yet is still sent, nothing is sent twice, and
    /// `RTP-Info` names the next packet.
    #[tokio::test]
    async fn a_play_while_playing_repeats_and_skips_nothing() {
        for (udp, publish) in [(false, false), (false, true), (true, false), (true, true)] {
            let row = format!("udp: {udp}, publish mount: {publish}");
            let state = if publish {
                make_state_with_publish_mount()
            } else {
                make_state_with_mount()
            };
            let (mut session, mut media) = ready_reader(&state, udp);
            let fanout = state.mounts.lock().unwrap()["/live"].fanout().clone();
            let push = |payload: &'static [u8]| {
                fanout.send(Bytes::from_static(payload)).unwrap();
            };
            let play = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
            assert_eq!(handle_play(&play, &state, &mut session).status, 200);
            push(b"first");
            let (ssrc, seq, payload) = media.next().await;
            assert_eq!(payload, b"first", "{row}");

            // On this single-threaded runtime the fanout takes nothing
            // before the next await.
            push(b"untaken");
            let answer = handle_play(&play, &state, &mut session);
            assert_eq!(answer.status, 200, "{row}");
            push(b"after");
            let nth = |n: u16, payload: &[u8]| (ssrc, seq.wrapping_add(n), payload.to_vec());
            assert_eq!(media.next().await, nth(1, b"untaken"), "{row}");
            assert_eq!(media.next().await, nth(2, b"after"), "{row}");
            // A second copy of "after" would stand before this one.
            push(b"last");
            assert_eq!(media.next().await, nth(3, b"last"), "{row}");
            let info = &answer.headers["rtp-info"];
            let next = format!(";seq={};", seq.wrapping_add(1));
            assert!(info.contains(&next), "{row}: {info} names not {next}");
        }
    }

    /// A fanout that ended by itself plays no more, so a PLAY starts a new
    /// one. The first ends on a failed write: the other end of its stream
    /// is gone.
    #[tokio::test]
    async fn a_play_after_the_fanout_ended_starts_a_new_one() {
        let state = make_state_with_mount();
        let (mut session, mut media) = ready_reader(&state, false);
        let mount = state.mounts.lock().unwrap()["/live"].fanout().clone();
        let play = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
        let (gone, other_end) = tokio::io::duplex(64);
        drop(other_end);
        let good = session
            .writer
            .replace(crate::rtsp::server::session::session_writer(gone));
        assert_eq!(handle_play(&play, &state, &mut session).status, 200);
        mount.send(Bytes::from_static(b"lost")).unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !matches!(
            &session.role,
            Role::Reader(ReaderSession {
                playback: Playback::Playing { fanout, .. },
                ..
            }) if fanout.is_finished()
        ) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the write did not fail"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(mount.receiver_count(), 0);

        session.writer = good;
        assert_eq!(handle_play(&play, &state, &mut session).status, 200);
        assert_eq!(mount.receiver_count(), 1);
        mount.send(Bytes::from_static(b"media")).unwrap();
        assert_eq!(media.next().await.2, b"media");
    }

    /// A PAUSE that meets the fanout between its look at the cancel and its
    /// numbering of a payload: the PLAY behind it reads its number after
    /// the fanout has taken that one, so it names the first packet of its
    /// own fanout, and the retired fanout's packet carries the number
    /// before it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_play_after_a_pause_names_its_own_fanouts_first_packet() {
        let bound = std::time::Duration::from_secs(10);
        let state = make_state_with_mount();
        let (mut session, mut media) = ready_reader(&state, false);
        let mount = state.mounts.lock().unwrap()["/live"].fanout().clone();
        let play = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
        let pause = make_req(RtspMethod::Pause, "rtsp://127.0.0.1:8554/live");
        assert_eq!(handle_play(&play, &state, &mut session).status, 200);
        let Role::Reader(reader) = &session.role else {
            panic!("not a reader");
        };
        let (checked, go_on) = reader.rtp.next_seq.pause_before_numbering();
        mount.send(Bytes::from_static(b"old")).unwrap();
        checked
            .recv_timeout(bound)
            .expect("the fanout looked at its cancel");

        let (info_tx, info) = std::sync::mpsc::channel();
        let requests = {
            let (state, runtime) = (Arc::clone(&state), tokio::runtime::Handle::current());
            std::thread::spawn(move || {
                let _runtime = runtime.enter();
                assert_eq!(handle_pause(&pause, &state, &mut session).status, 200);
                let answer = handle_play(&play, &state, &mut session);
                assert_eq!(answer.status, 200);
                info_tx.send(answer.headers["rtp-info"].clone()).unwrap();
                session
            })
        };
        // The PLAY's read waits for the fanout to take its number. One
        // that does not wait names, within this margin, the number the
        // retired fanout then takes.
        let early = info
            .recv_timeout(std::time::Duration::from_millis(200))
            .ok();
        go_on.send(()).unwrap();
        let info = early.unwrap_or_else(|| info.recv_timeout(bound).expect("both are answered"));
        let _session = requests.join().unwrap();

        let (_, old, payload) = media.next().await;
        assert_eq!(payload, b"old");
        mount.send(Bytes::from_static(b"new")).unwrap();
        let (_, new, payload) = media.next().await;
        assert_eq!(payload, b"new");
        assert_eq!(new, old.wrapping_add(1));
        let named = format!(";seq={new};");
        assert!(
            info.contains(&named),
            "{info} names not {named}, its own fanout's first packet"
        );
    }

    /// A reader that is playing or paused cannot be set up again: the
    /// running fanout would keep serving the old setup. Refused with 455,
    /// and the reader stays as it was.
    #[tokio::test]
    async fn setup_after_play_or_pause_on_a_reader_is_455() {
        let state = make_state_with_mount();
        let mut session = ServerSessionState::new();
        assert_eq!(
            handle_setup(&interleaved_setup_request(), &state, &mut session).status,
            200
        );
        let session_id = session.session_id().unwrap().to_string();
        session.install_test_fanout(tokio::spawn(std::future::pending::<()>()));

        let resp = handle_setup(&interleaved_setup_request(), &state, &mut session);
        assert_eq!(resp.status, 455, "SETUP while playing");
        assert_eq!(session.session_id(), Some(session_id.as_str()));
        assert!(session.is_playing());

        session.retire_fanout();
        let resp = handle_setup(&interleaved_setup_request(), &state, &mut session);
        assert_eq!(resp.status, 455, "SETUP while paused");
        assert_eq!(session.session_id(), Some(session_id.as_str()));
    }

    /// A second SETUP on a reader that has not played yet is accepted and
    /// replaces the first: new session id, role still a ready reader.
    #[test]
    fn setup_after_a_first_setup_on_a_ready_reader_replaces_it() {
        let state = make_state_with_mount();
        let mut session = ServerSessionState::new();
        assert_eq!(
            handle_setup(&interleaved_setup_request(), &state, &mut session).status,
            200
        );
        let first = session.session_id().unwrap().to_string();

        let resp = handle_setup(&interleaved_setup_request(), &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        assert_ne!(session.session_id().unwrap(), first);
        assert!(matches!(
            &session.role,
            Role::Reader(ReaderSession {
                playback: Playback::Ready,
                ..
            })
        ));
    }

    #[test]
    fn setup_against_multicast_mount_rejects_tcp_with_461() {
        let state = make_state_with_multicast_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/mc");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP/TCP;unicast;interleaved=0-1".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 461);
    }

    #[test]
    fn setup_unknown_mount_returns_404() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/nope");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=5004-5005".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 404);
    }

    /// Multicast SETUP returns the multicast Transport response shape
    /// (destination + port + ttl) without binding a per-session UDP
    /// pair.
    #[test]
    fn setup_against_multicast_mount_returns_multicast_transport() {
        let state = make_state_with_multicast_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/mc");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;multicast;client_port=5004-5005".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        let transport_resp = resp.headers.get("transport").unwrap();
        assert!(transport_resp.contains("multicast"));
        assert!(transport_resp.contains("destination=239.0.0.1"));
        assert!(transport_resp.contains("port=5004-5005"));
        assert!(transport_resp.contains("ttl=4"));
        // Multicast SETUP doesn't bind per-session UDP sockets — the
        // per-mount sender drives the actual sends.
        assert!(matches!(
            &session.role,
            Role::Reader(ReaderSession {
                transport: ReaderTransport::Multicast,
                ..
            })
        ));
        assert!(session.session_id().is_some());
    }

    /// Guard: a multicast group port of 65535 must not panic (no u16
    /// overflow building the RTCP companion port in the Transport
    /// header) and must emit a single-port range, not a wrap-to-0.
    #[test]
    fn setup_multicast_group_port_65535_does_not_panic() {
        let state = make_state_with_multicast_mount_at_port(u16::MAX);
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/mc");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;multicast;client_port=5004-5005".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        let transport_resp = resp.headers.get("transport").unwrap();
        // Single-port range (no 65536 companion); never port=65535-0.
        assert!(
            transport_resp.contains("port=65535;"),
            "got: {transport_resp}"
        );
    }

    // ── Adversarial SETUP Transport parsing (unauthenticated path) ──────

    /// A reversed client_port pair (hi-lo) must be rejected with 400, not
    /// silently accepted as a bogus range.
    #[test]
    fn setup_with_reversed_client_port_returns_400() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=5005-5004".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 400);
    }

    /// An invalid (non-numeric) client_port must be rejected with 400, not
    /// silently mapped to 0.
    #[test]
    fn setup_with_invalid_client_port_returns_400() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=abc-def".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 400);
    }

    /// A UDP unicast SETUP that omits client_port must be rejected (461
    /// Unsupported Transport) — the server must NOT bind a socket pair and
    /// echo a bogus client_port=0-0.
    #[tokio::test]
    async fn setup_udp_unicast_without_client_port_returns_461() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        // UDP unicast with NO client_port param.
        req.headers
            .insert("transport".into(), "RTP/AVP;unicast".into());
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 461);
        assert!(matches!(session.role, Role::Idle));
    }

    /// The reader slot is taken after the refusals of the request itself:
    /// on a server with no reader slots a UDP SETUP without a client_port
    /// still reads 461 and keeps its connection.
    #[test]
    fn a_setup_refused_for_its_transport_reads_that_refusal_at_the_reader_cap() {
        let mut builder = crate::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.max_readers(0);
        let state = crate::rtsp::server::test_state_with(builder);
        add_live_mount(&state);
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers
            .insert("transport".into(), "RTP/AVP;unicast".into());
        let mut session = ServerSessionState::new();
        assert_eq!(handle_setup(&req, &state, &mut session).status, 461);
        assert!(!session.close_after_reply);

        let resp = handle_setup(&interleaved_setup_request(), &state, &mut session);
        assert_eq!(resp.status, 453, "the cap itself is still enforced");
        assert!(session.close_after_reply);
    }

    /// The reader slot is taken before any transport is allocated, so a
    /// reader refused by the cap costs the server no socket. A server
    /// without a local address cannot allocate a UDP port pair (500); over
    /// the cap the same SETUP reads 453, so the cap was checked first.
    #[test]
    fn a_reader_over_the_cap_is_refused_before_its_transport_is_allocated() {
        let setup = || {
            let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
            req.headers.insert(
                "transport".into(),
                "RTP/AVP;unicast;client_port=5004-5005".into(),
            );
            req
        };
        for (max_readers, status) in [(None, 500), (Some(0), 453)] {
            let mut builder = crate::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
            if let Some(cap) = max_readers {
                builder.max_readers(cap);
            }
            let state = crate::rtsp::server::test_state_with(builder);
            add_live_mount(&state);
            *state.local_addr.lock().unwrap() = None;
            let mut session = ServerSessionState::new();
            let resp = handle_setup(&setup(), &state, &mut session);
            assert_eq!(resp.status, status, "max_readers {max_readers:?}");
            assert!(matches!(session.role, Role::Idle));
        }
    }

    /// client_port=65535 has no valid RTCP companion (65536 overflows
    /// u16). The single-value form (`client_port=65535`) must be rejected
    /// with 400 rather than fabricating a wrapped companion.
    #[test]
    fn setup_with_single_max_client_port_returns_400() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;unicast;client_port=65535".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 400);
    }

    /// Mixed-case Transport parameter keys (`Client_Port=`, `UNICAST`)
    /// must parse correctly per RFC 7826 (case-insensitive param names).
    #[tokio::test]
    async fn setup_with_mixed_case_keys_returns_200() {
        let state = make_state_with_mount();
        let mut req = make_req(RtspMethod::Setup, "rtsp://127.0.0.1:8554/live");
        req.headers.insert(
            "transport".into(),
            "RTP/AVP;UNICAST;Client_Port=5004-5005".into(),
        );
        let mut session = ServerSessionState::new();
        let resp = handle_setup(&req, &state, &mut session);
        assert_eq!(resp.status, 200, "got: {} {}", resp.status, resp.reason);
        let transport_resp = resp.headers.get("transport").unwrap();
        assert!(
            transport_resp.contains("client_port=5004-5005"),
            "transport missing client_port echo: {transport_resp}"
        );
    }

    #[test]
    fn generate_session_id_is_16_hex_chars() {
        let id = generate_session_id();
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn generate_session_id_changes_each_call() {
        let a = generate_session_id();
        let b = generate_session_id();
        assert_ne!(a, b);
    }

    // ── PLAY / PAUSE / TEARDOWN handler tests ────────────────────────────

    #[test]
    fn play_before_setup_returns_454() {
        let state = make_state_with_mount();
        let req = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
        let mut session = ServerSessionState::new();
        let resp = handle_play(&req, &state, &mut session);
        assert_eq!(resp.status, 454);
    }

    #[test]
    fn pause_before_setup_returns_454() {
        let state = make_state_with_mount();
        let req = make_req(RtspMethod::Pause, "rtsp://127.0.0.1:8554/live");
        let mut session = ServerSessionState::new();
        let resp = handle_pause(&req, &state, &mut session);
        assert_eq!(resp.status, 454);
    }

    /// A unicast mount at `/live` on a server with room for one reader.
    fn make_state_with_one_reader_slot() -> Arc<ServerState> {
        let mut builder = crate::RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
        builder.max_readers(1);
        let state = crate::rtsp::server::test_state_with(builder);
        add_live_mount(&state);
        state
    }

    fn add_live_mount(state: &Arc<ServerState>) {
        let mount_state = MountState::new(
            "/live",
            MountKind::Unicast,
            test_muxer_cfg(),
            256,
            state.ended(),
        )
        .expect("mount state constructs");
        state
            .mounts
            .lock()
            .unwrap()
            .insert("/live".into(), MountEntry::Local(mount_state));
    }

    /// Take `/live` out of the table as `RtspServer::remove_mount` does.
    fn remove_live_mount(state: &Arc<ServerState>) {
        let entry = state.mounts.lock().unwrap().remove("/live").unwrap();
        let MountEntry::Local(m) = entry else {
            unreachable!("a local mount")
        };
        m.removed.cancel();
    }

    /// The rest of a test whose reader `a` lost its own mount: its PLAY
    /// reads 404 and ends its role, so its slot is free for a second reader
    /// under a cap of one, and its next PLAY reads like one from a session
    /// that never set up.
    fn assert_a_play_on_a_lost_mount_ends_the_role(
        state: &Arc<ServerState>,
        a: &mut ServerSessionState,
    ) {
        let play = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
        assert_eq!(handle_play(&play, state, a).status, 404);
        assert!(matches!(a.role, Role::Idle), "the reader's role ended");
        assert!(a.reader_slot.is_none());
        assert_eq!(state.active_readers.load(Ordering::Relaxed), 0);

        if !state.mounts.lock().unwrap().contains_key("/live") {
            add_live_mount(state);
        }
        let mut b = ServerSessionState::new();
        let resp = handle_setup(&interleaved_setup_request(), state, &mut b);
        assert_eq!(resp.status, 200, "a second reader gets the freed slot");

        assert_eq!(handle_play(&play, state, a).status, 454);
    }

    /// A reader whose SETUP completed while its mount was being removed is
    /// not among the sessions the removal ends; its PLAY finds the mount
    /// gone and ends its role.
    #[test]
    fn a_play_that_finds_its_own_mount_removed_ends_the_role_and_frees_the_slot() {
        let state = make_state_with_one_reader_slot();
        let mut a = ServerSessionState::new();
        assert_eq!(
            handle_setup(&interleaved_setup_request(), &state, &mut a).status,
            200
        );
        assert_eq!(state.active_readers.load(Ordering::Relaxed), 1);
        remove_live_mount(&state);
        assert_a_play_on_a_lost_mount_ends_the_role(&state, &mut a);
    }

    /// A mount added again at the reader's path is not the one it set up:
    /// its PLAY does not play the new mount, it ends the role as above.
    #[test]
    fn a_play_after_its_mount_was_replaced_at_the_same_path_ends_the_role() {
        let state = make_state_with_one_reader_slot();
        let mut a = ServerSessionState::new();
        assert_eq!(
            handle_setup(&interleaved_setup_request(), &state, &mut a).status,
            200
        );
        remove_live_mount(&state);
        add_live_mount(&state);
        assert_a_play_on_a_lost_mount_ends_the_role(&state, &mut a);
    }

    /// A `Session` header names another session when its id (the token
    /// before `;`, trimmed) is not the connection's, or when the connection
    /// has none; no header names none.
    #[test]
    fn names_another_session_compares_the_id_before_its_parameters() {
        let with = |sid: Option<&str>| {
            let mut req = make_req(RtspMethod::Play, "rtsp://h/live");
            if let Some(sid) = sid {
                req.headers.insert("session".into(), sid.into());
            }
            req
        };
        let idle = ServerSessionState::new();
        let mut reader = ServerSessionState::new();
        reader.set_role(Role::Reader(ReaderSession {
            session_id: "abc".into(),
            mount_path: "/live".into(),
            mount: crate::rtsp::server::mount::MountIdentity::none(),
            setup_uri: String::new(),
            transport: ReaderTransport::Multicast,
            playback: Playback::Ready,
            rtp: crate::rtsp::server::session::ReaderRtp::new(),
        }));
        for (sid, on_idle, on_reader) in [
            (None, false, false),
            (Some("abc"), true, false),
            (Some("abc;timeout=60"), true, false),
            (Some(" abc ; timeout=60"), true, false),
            (Some("abcd"), true, true),
            (Some("ab"), true, true),
            (Some("ABC"), true, true),
            (Some(""), true, true),
            (Some(";abc"), true, true),
        ] {
            assert_eq!(
                names_another_session(&with(sid), &idle),
                on_idle,
                "{sid:?} on idle"
            );
            assert_eq!(
                names_another_session(&with(sid), &reader),
                on_reader,
                "{sid:?} on reader abc"
            );
        }
    }

    /// TEARDOWN clears session state and returns 200 OK even after only
    /// SETUP (no PLAY). No fanout handle was ever set, so the cleanup
    /// path takes the `Option::take` → `None` branch.
    #[test]
    fn teardown_after_setup_returns_200_and_clears_state() {
        let state = make_state_with_mount();
        let req = make_req(RtspMethod::Teardown, "rtsp://127.0.0.1:8554/live");
        let mut session = ServerSessionState::new();
        session.set_role(Role::Reader(ReaderSession {
            session_id: "abc123".into(),
            mount_path: "/live".into(),
            mount: crate::rtsp::server::mount::MountIdentity::none(),
            setup_uri: String::new(),
            transport: ReaderTransport::Multicast,
            playback: Playback::Ready,
            rtp: crate::rtsp::server::session::ReaderRtp::new(),
        }));
        let resp = handle_teardown(&req, &state, &mut session);
        assert_eq!(resp.status, 200);
        assert!(matches!(session.role, Role::Idle));
        // Session header is echoed when a session was active.
        assert_eq!(
            resp.headers.get("session").map(String::as_str),
            Some("abc123")
        );
    }

    /// play_response_ok must embed the caller-supplied seq and rtptime values,
    /// not hardcoded zeros.  This is the server side of RFC 7826 §18.45: the
    /// PLAY response RTP-Info header carries the values the fanout starts from.
    #[test]
    fn play_response_ok_embeds_initial_seq_and_rtptime() {
        let req = make_req(RtspMethod::Play, "rtsp://127.0.0.1:8554/live");
        let resp = play_response_ok(&req, "sid123", "rtsp://127.0.0.1:8554/live", 0xBEEF, 12345);
        assert_eq!(resp.status, 200);
        let rtp_info = resp
            .headers
            .get("rtp-info")
            .expect("rtp-info header present");
        // 0xBEEF = 48879 decimal.
        assert!(
            rtp_info.contains("seq=48879"),
            "rtp-info must contain actual seq=48879: {rtp_info}"
        );
        assert!(
            rtp_info.contains("rtptime=12345"),
            "rtp-info must contain actual rtptime=12345: {rtp_info}"
        );
        // Guard: a zero-regression would be caught here.
        assert!(
            !rtp_info.contains("seq=0;rtptime=0"),
            "rtp-info must not hardcode zeros: {rtp_info}"
        );
    }

    /// `compute_udp_play_target` must take the IP from the TCP peer address
    /// and combine it with the RTP port the client advertised in SETUP.
    /// This is the core correctness property: a remote client at 10.0.0.5
    /// whose SETUP said `client_port=5004-5005` must receive RTP at
    /// 10.0.0.5:5004, not 127.0.0.1:5004.
    #[test]
    fn compute_udp_play_target_uses_real_peer_ip() {
        let peer: std::net::SocketAddr = "10.0.0.5:40000".parse().unwrap();
        let target = compute_udp_play_target(peer, 5004);
        assert_eq!(
            target,
            "10.0.0.5:5004".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    /// Loopback peer: the peer IP is 127.0.0.1, so the target must also
    /// be 127.0.0.1 (existing integration-test shape is unaffected).
    #[test]
    fn compute_udp_play_target_preserves_loopback() {
        let peer: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
        let target = compute_udp_play_target(peer, 5004);
        assert_eq!(
            target,
            "127.0.0.1:5004".parse::<std::net::SocketAddr>().unwrap()
        );
    }

    /// A link-local IPv6 peer is reached by one interface, the one its
    /// scope id names: the target keeps it, or the system picks the
    /// interface the media leaves by.
    #[test]
    fn compute_udp_play_target_keeps_an_ipv6_scope_id() {
        let ip = "fe80::1".parse().unwrap();
        let peer = std::net::SocketAddrV6::new(ip, 40000, 0, 3);
        let target = compute_udp_play_target(peer.into(), 5004);
        let wanted = SocketAddr::V6(std::net::SocketAddrV6::new(ip, 5004, 0, 3));
        assert_eq!(target, wanted, "the target is {target}, not {wanted}");
    }

    /// Only a scoped peer has a scope id to keep: a global IPv6 peer and an
    /// IPv4-mapped one have none, and the target gets none.
    #[test]
    fn compute_udp_play_target_adds_no_ipv6_scope_id() {
        for ip in ["2001:db8::5", "::ffff:10.0.0.5"] {
            let ip = ip.parse().unwrap();
            let peer = std::net::SocketAddrV6::new(ip, 40000, 0, 0);
            let target = compute_udp_play_target(peer.into(), 5004);
            let wanted = SocketAddr::V6(std::net::SocketAddrV6::new(ip, 5004, 0, 0));
            assert_eq!(target, wanted, "the target is {target}, not {wanted}");
        }
    }
}
