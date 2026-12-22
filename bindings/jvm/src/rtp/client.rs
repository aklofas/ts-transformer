//! `org.tstrans.rtp` RTSP client JNI surface — `RtspClient`, `RtspSession`,
//! `RtspCancelHandle`, and the auth/config/stats value types' native backing.
//! Ports tst-py's `bindings/python/src/rtp/client.rs`, including
//! `nConnectH264` (RtspClient) + `nIntoH264Receiver` (RtspSession).

use crate::dial_addrs::{address_from_bytes, read_packed};
use crate::jutil::FindClass;
use crate::panic::jni_native;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::Duration;

use jni::Env;
use jni::jni_str;
use jni::objects::{JByteArray, JString};
use jni::strings::JNIString;
use jni::sys::{jboolean, jint, jlong};

use secrecy::SecretString;
use tst_core::mpegts::demux::DemuxerConfig;
use tst_core::transport::TransportCancel;
use tst_pipeline::binding::BindingErrorKind;
use tst_rtp::AuthSchemes;
use tst_rtp::H264DepayConfig;
use tst_rtp::RtspClientBuilder;
use tst_rtp::RtspMediaSource;
use tst_rtp::RtspTransportPref;
use tst_rtp::RtspVersion;
use tst_rtp::error::RtspError;
use tst_rtp::rtsp::client::RtspCancelHandle as RustRtspCancel;
use tst_rtp::rtsp::client::RtspClient as RustRtspClient;
use tst_rtp::rtsp::client::session::RtspSession as RustRtspSession;

use crate::handle::{HandleRegistry, TryWith};
use crate::mpegts::build_demux_config_from_args;

use super::demux_receiver_handle_from_transport;
use super::errors::{rtsp_error_to_jvm, throw_rtsp, throw_runtime_unless_pending};

/// What every call that takes a session's client or data plane reports once a panic
/// poisoned that lock: the session is unusable from then on, and `close()` still ends
/// it.
const POISONED: &str = "RtspSession: the session's lock was poisoned by a panic in an earlier call";

fn throw_poisoned(env: &mut Env) {
    throw_rtsp(env, BindingErrorKind::Closed, POISONED);
}

/// Parse `RtspClientConfig.tlsRootCertsPem` (a PEM bundle) into a
/// `rustls::RootCertStore` and hand it to the builder — `rtsps://`
/// verification against a private CA. Port of tst-py's `apply_tls_roots`
/// (bindings/python/src/rtp/client.rs) with identical error semantics:
/// invalid PEM / rejected anchor / zero certs all throw kind TLS. A null
/// Java array is a no-op (platform native trust roots). Returns None with
/// a pending exception on failure.
fn apply_tls_roots(
    env: &mut Env,
    builder: RtspClientBuilder,
    pem: &JByteArray<'_>,
) -> Option<RtspClientBuilder> {
    if pem.is_null() {
        return Some(builder);
    }
    let bytes = match env.convert_byte_array(pem) {
        Ok(b) => b,
        Err(e) => {
            throw_runtime_unless_pending(env, e.to_string());
            return None;
        }
    };
    use tst_core::net::tls::TlsLoadError as E;
    match tst_core::net::tls::load_root_store(&bytes) {
        Ok(roots) => Some(builder.tls_root_certs(roots)),
        Err(e) => {
            let detail = match e {
                E::Pem { source, .. } => format!("tlsRootCertsPem: invalid PEM: {source}"),
                E::NoCertificates { .. } => "tlsRootCertsPem contains no certificates".to_string(),
                E::TrustAnchor(err) => {
                    format!("tlsRootCertsPem: certificate rejected as trust anchor: {err}")
                }
                other => format!("tlsRootCertsPem: {other}"),
            };
            throw_rtsp(env, BindingErrorKind::RtspTls, &detail);
            None
        }
    }
}

/// The optional settings of `RtspClientConfig` the client factories pass on: a
/// millisecond value of 0 is unset (the Java config refuses 0 and below, so 0
/// only stands for unset), a null user agent is unset. Unset keeps the
/// builder's default.
///
/// `transport_pref`, `rtsp_version` and `media_source_kind` are the Java
/// `code()`s; 0 leaves the URL's key (the transport, the version) or the
/// client's default (the media source) in charge. `media_source_ip` holds the
/// 4 or 16 address bytes of an `ip()` source. A port range of `(0, 0)` is
/// unset; the Java config has already refused one that holds no pair. A `sndbuf` of
/// 0 is unset (the Java config refuses 0 and below), an `undelivered_timeout_ms`
/// of 0 likewise. A null `connect_to` is unset; the Java config has already
/// refused one the client would not dial.
pub(crate) struct ClientSettings<'a, 'l> {
    pub(crate) keepalive_interval_ms: jlong,
    pub(crate) connect_timeout_ms: jlong,
    pub(crate) request_timeout_ms: jlong,
    pub(crate) user_agent: &'a JString<'l>,
    pub(crate) transport_pref: jint,
    pub(crate) rtsp_version: jint,
    pub(crate) media_source_kind: jint,
    pub(crate) media_source_ip: &'a JByteArray<'l>,
    pub(crate) udp_port_low: jint,
    pub(crate) udp_port_high: jint,
    pub(crate) sndbuf: jint,
    pub(crate) connect_to: &'a JByteArray<'l>,
    pub(crate) undelivered_timeout_ms: jlong,
}

jni_native! {
    /// `RtspClient.nIsUsableMediaSource(byte[])`: whether an `ip()` media
    /// source's address bytes name an address a datagram can come from, by
    /// the rule `RtspClientBuilder::connect` refuses one by, for
    /// `RtspClientConfig.Builder.mediaSource` to refuse the value where it is
    /// set. Bytes of another length than 4 or 16 are not an address: false.
    fn Java_org_tstrans_rtp_RtspClient_nIsUsableMediaSource(
        env,
        _class,
        address: JByteArray<'_>,
    ) -> jboolean = false => {
        if address.is_null() {
            return false;
        }
        match env.convert_byte_array(&address) {
            Ok(bytes) => address_from_bytes(&bytes)
                .is_some_and(|ip| RtspMediaSource::Ip(ip).is_usable()),
            Err(e) => {
                throw_runtime_unless_pending(env, e.to_string());
                false
            }
        }
    }
}

jni_native! {
    /// `RtspClient.nCheckDialAddrs(byte[])`: throws `IllegalArgumentException`
    /// for addresses `RtspClientBuilder::connect` would refuse, for
    /// `RtspClientConfig.Builder.connectTo` to refuse them where they are set.
    fn Java_org_tstrans_rtp_RtspClient_nCheckDialAddrs(
        env,
        _class,
        addrs: JByteArray<'_>,
    ) = () => {
        let _ = read_packed(env, &addrs);
    }
}

/// `settings`' transport preference, RTSP version, media source, UDP port
/// range, send buffer and addresses to dial applied to `builder`. `None` with a
/// `RuntimeException` pending for a code the Java side does not send (enum
/// drift) or address bytes that are not an address.
fn apply_session_settings(
    env: &mut Env,
    mut builder: RtspClientBuilder,
    settings: &ClientSettings<'_, '_>,
) -> Option<RtspClientBuilder> {
    match settings.transport_pref {
        0 => {}
        1 => builder = builder.transport_preference(RtspTransportPref::ForceUdp),
        2 => builder = builder.transport_preference(RtspTransportPref::ForceTcp),
        other => {
            throw_runtime_unless_pending(env, format!("unknown TransportPref code {other}"));
            return None;
        }
    }
    match settings.rtsp_version {
        0 => {}
        1 => builder = builder.rtsp_version(RtspVersion::V2_0),
        other => {
            throw_runtime_unless_pending(env, format!("unknown RtspVersion code {other}"));
            return None;
        }
    }
    let source = match settings.media_source_kind {
        0 => RtspMediaSource::SetupReply,
        1 => {
            let bytes = if settings.media_source_ip.is_null() {
                Vec::new()
            } else {
                match env.convert_byte_array(settings.media_source_ip) {
                    Ok(b) => b,
                    Err(e) => {
                        throw_runtime_unless_pending(env, e.to_string());
                        return None;
                    }
                }
            };
            match address_from_bytes(&bytes) {
                Some(ip) => RtspMediaSource::Ip(ip),
                None => {
                    throw_runtime_unless_pending(
                        env,
                        format!("MediaSource.ip: {} address bytes", bytes.len()),
                    );
                    return None;
                }
            }
        }
        2 => RtspMediaSource::Any,
        other => {
            throw_runtime_unless_pending(env, format!("unknown MediaSource code {other}"));
            return None;
        }
    };
    builder = builder.media_source(source);
    match (settings.udp_port_low, settings.udp_port_high) {
        (0, 0) => {}
        (lo, hi) => match (u16::try_from(lo), u16::try_from(hi)) {
            (Ok(lo), Ok(hi)) => builder = builder.udp_port_range(lo, hi),
            _ => {
                throw_runtime_unless_pending(env, format!("udpPortRange {lo}-{hi} out of range"));
                return None;
            }
        },
    }
    if settings.sndbuf > 0 {
        // A size the Java side cannot send (above 256 MiB) is still refused by `connect`.
        builder = builder.sndbuf(settings.sndbuf as usize);
    }
    if !settings.connect_to.is_null() {
        builder = builder.connect_to(&read_packed(env, settings.connect_to)?);
    }
    if let Some(t) = set_ms(settings.undelivered_timeout_ms) {
        builder = builder.undelivered_timeout(t);
    }
    Some(builder)
}

/// `ms` as a duration, `None` for unset (0 or below).
fn set_ms(ms: jlong) -> Option<Duration> {
    u64::try_from(ms)
        .ok()
        .filter(|&v| v > 0)
        .map(Duration::from_millis)
}

/// The `RtspClientBuilder` every client factory starts from (`RtspClient.nConnect`,
/// `nConnectH264` and `nPush`): the URL parsed, the credentials when `auth_user` is
/// not null, keepalive pings unless `keepalive` is false, the `settings` that are
/// set, and the custom trust roots of a non-null `tls_root_certs_pem`. `None` with a pending exception:
/// `RtspException` for a URL the builder refuses or a PEM bundle `apply_tls_roots`
/// refuses, `RuntimeException` for a Java string JNI cannot read.
///
/// A null `auth_password` is the empty password. The Digest algorithm is not
/// passed: the client picks it from the server's `WWW-Authenticate` header.
/// `digest_only` (a `DigestAuth` credential) refuses a challenge that offers no
/// Digest.
#[allow(clippy::too_many_arguments)]
pub(super) fn client_builder(
    env: &mut Env,
    url: &JString<'_>,
    auth_user: &JString<'_>,
    auth_password: &JString<'_>,
    digest_only: jboolean,
    keepalive: jboolean,
    settings: &ClientSettings<'_, '_>,
    tls_root_certs_pem: &JByteArray<'_>,
) -> Option<RtspClientBuilder> {
    let url_str: String = match url.try_to_string(env) {
        Ok(s) => s,
        Err(e) => {
            throw_runtime_unless_pending(env, e.to_string());
            return None;
        }
    };
    let mut builder = match RtspClientBuilder::new(&url_str) {
        Ok(b) => b,
        Err(e) => {
            rtsp_error_to_jvm(env, e);
            return None;
        }
    };
    if !auth_user.is_null() {
        let user: String = match auth_user.try_to_string(env) {
            Ok(s) => s,
            Err(e) => {
                throw_runtime_unless_pending(env, e.to_string());
                return None;
            }
        };
        let pw: String = if auth_password.is_null() {
            String::new()
        } else {
            match auth_password.try_to_string(env) {
                Ok(s) => s,
                Err(e) => {
                    throw_runtime_unless_pending(env, e.to_string());
                    return None;
                }
            }
        };
        builder = builder.auth(user, SecretString::from(pw));
        if digest_only {
            builder = builder.auth_schemes(AuthSchemes::DigestOnly);
        }
    }
    if !keepalive {
        builder = builder.no_auto_keepalive(true);
    }
    if let Some(t) = set_ms(settings.keepalive_interval_ms) {
        builder = builder.keepalive_interval(t);
    }
    if let Some(t) = set_ms(settings.connect_timeout_ms) {
        builder = builder.connect_timeout(t);
    }
    if let Some(t) = set_ms(settings.request_timeout_ms) {
        builder = builder.request_timeout(Some(t));
    }
    if !settings.user_agent.is_null() {
        match settings.user_agent.try_to_string(env) {
            // A control byte in it is refused by `connect`, before any I/O.
            Ok(ua) => builder = builder.user_agent(ua),
            Err(e) => {
                throw_runtime_unless_pending(env, e.to_string());
                return None;
            }
        }
    }
    let builder = apply_session_settings(env, builder, settings)?;
    // Before any connect I/O.
    apply_tls_roots(env, builder, tls_root_certs_pem)
}

/// Boxed behind `org.tstrans.rtp.RtspCancelHandle.handle`. A pull session's
/// handle wraps tst-rtp's `RtspCancelHandle`; a push session's also marks the
/// caller's cancel in the session's slot before it fires the push's.
pub(super) struct JniRtspCancel {
    pub(super) inner: Arc<dyn TransportCancel + Send + Sync>,
}

/// Per-type leased-handle registry for `org.tstrans.rtp.RtspCancelHandle`. A
/// cancel target — register with `insert` (cancel = None).
static REGISTRY_CANCEL: LazyLock<HandleRegistry<JniRtspCancel>> =
    LazyLock::new(HandleRegistry::new);

/// Per-type leased-handle registry for `org.tstrans.rtp.RtspSession`. No registry
/// cancel hook: `nClose` fires the session's stored cancel itself, and only when
/// a control call holds the client (see [`close_client`]).
static REGISTRY_SESSION: LazyLock<HandleRegistry<JniRtspSession>> =
    LazyLock::new(HandleRegistry::new);

impl JniRtspCancel {
    pub(super) fn into_handle(self) -> jlong {
        REGISTRY_CANCEL.insert(self) as jlong
    }
}

jni_native! {
    /// Flip the cancel flag. A pause/play/teardown waiting for its reply
    /// notices it within 100 ms; one stalled in its write only when the write
    /// completes, its deadline passes or the 5 s write stall ends the
    /// connection. Guards a closed (zero) handle.
    fn Java_org_tstrans_rtp_RtspCancelHandle_nCancel(env, _class, handle: jlong) = () => {
        if REGISTRY_CANCEL
            .with(handle as u64, |c| c.inner.cancel())
            .is_none()
        {
            crate::error::throw_closed(env, "RtspCancelHandle");
        }
    }
}

jni_native! {
    /// Report whether the backing flag has been flipped. Guards a closed handle.
    fn Java_org_tstrans_rtp_RtspCancelHandle_nIsCancelled(
        env,
        _class,
        handle: jlong,
    ) -> jboolean = false => {
        match REGISTRY_CANCEL.try_with(handle as u64, |c| c.inner.is_cancelled()) {
            TryWith::Ran(v) => v,
            _ => {
                crate::error::throw_closed(env, "RtspCancelHandle");
                false
            }
        }
    }
}

jni_native! {
    /// Free the boxed cancel handle.
    fn Java_org_tstrans_rtp_RtspCancelHandle_nClose(_env, _class, handle: jlong) = () => {
        // Atomic + idempotent drop.
        let _ = REGISTRY_CANCEL.close(handle as u64);
    }
}

/// Native backing for `org.tstrans.rtp.RtspSession`. Faithful port of tst-py's
/// `PyRtspSession`: `client` + `session` behind `Arc<Mutex<Option<..>>>` (so the
/// control natives clone the Arc and lock, never holding a `&mut` to the box);
/// `torn_down` so a duplicate teardown is a no-op. The client is `None` once a
/// close has taken it.
///
/// `h264_depay_config` is stashed only when created via `nConnectH264` (the H.264
/// path — it carries the SDP-negotiated payload type and out-of-band SPS/PPS).
/// `nIntoH264Receiver` takes it + the data-plane session together; `None` when
/// the session was created via plain `nConnect` (MP2T path) or after consumption.
struct JniRtspSession {
    client: Arc<Mutex<Option<RustRtspClient>>>,
    /// A clone of the client's cancel, taken at connect and kept outside the
    /// client mutex, which a parked control call holds for up to the request
    /// timeout: `nCancelHandle` and the close read it without that wait.
    rtsp_cancel: RustRtspCancel,
    session: Arc<Mutex<Option<RustRtspSession>>>,
    torn_down: Arc<AtomicBool>,
    /// `Some(_)` only for `nConnectH264`-created sessions. `None` for
    /// plain `nConnect` sessions and after `nIntoH264Receiver` has consumed it.
    h264_depay_config: Arc<Mutex<Option<H264DepayConfig>>>,
}

jni_native! {
    /// `RtspClient.nConnect(url, authUser, authPassword, digestOnly, keepalive, tlsRootCertsPem,
    /// keepaliveIntervalMs, connectTimeoutMs, requestTimeoutMs, userAgent, transportPref,
    /// rtspVersion, mediaSourceKind, mediaSourceIp, udpPortLow, udpPortHigh, sndbuf, connectTo,
    /// undeliveredTimeoutMs)`
    /// — run OPTIONS/DESCRIBE/SETUP/PLAY, return a `Box<JniRtspSession>` handle, or 0
    /// with a pending `RtspException` on failure. Ports `PyRtspClient::connect`.
    fn Java_org_tstrans_rtp_RtspClient_nConnect(
        env,
        _class,
        url: JString<'_>,
        auth_user: JString<'_>,
        auth_password: JString<'_>,
        digest_only: jboolean,
        keepalive: jboolean,
        tls_root_certs_pem: JByteArray<'_>,
        keepalive_interval_ms: jlong,
        connect_timeout_ms: jlong,
        request_timeout_ms: jlong,
        user_agent: JString<'_>,
        transport_pref: jint,
        rtsp_version: jint,
        media_source_kind: jint,
        media_source_ip: JByteArray<'_>,
        udp_port_low: jint,
        udp_port_high: jint,
        sndbuf: jint,
        connect_to: JByteArray<'_>,
        undelivered_timeout_ms: jlong,
    ) -> jlong = 0 => {
        let settings = ClientSettings {
            keepalive_interval_ms,
            connect_timeout_ms,
            request_timeout_ms,
            user_agent: &user_agent,
            transport_pref,
            rtsp_version,
            media_source_kind,
            media_source_ip: &media_source_ip,
            udp_port_low,
            udp_port_high,
            sndbuf,
            connect_to: &connect_to,
            undelivered_timeout_ms,
        };
        let Some(builder) = client_builder(
            env,
            &url,
            &auth_user,
            &auth_password,
            digest_only,
            keepalive,
            &settings,
            &tls_root_certs_pem,
        ) else {
            return 0; // exception pending
        };

        // Drive the control-plane to PLAY (network I/O). Ports tst-py's
        // allow_threads closure — JNI has no GIL to release.
        let result: Result<(RustRtspClient, RustRtspSession), RtspError> = (|| {
            let mut client = builder.connect()?;
            let _opts = client.options()?;
            let sdp = client.describe()?;
            let session = client.setup_mp2t_auto(&sdp)?;
            let _info = client.play()?;
            Ok((client, session))
        })();

        let (client, session) = match result {
            Ok(pair) => pair,
            Err(e) => {
                rtsp_error_to_jvm(env, e);
                return 0;
            }
        };

        REGISTRY_SESSION.insert(JniRtspSession {
            rtsp_cancel: client.cancel_handle(),
            client: Arc::new(Mutex::new(Some(client))),
            session: Arc::new(Mutex::new(Some(session))),
            torn_down: Arc::new(AtomicBool::new(false)),
            h264_depay_config: Arc::new(Mutex::new(None)), // MP2T path — no H.264 config
        }) as jlong
    }
}

jni_native! {
    /// `RtspClient.nConnectH264(url, authUser, authPassword, digestOnly, keepalive, tlsRootCertsPem,
    /// keepaliveIntervalMs, connectTimeoutMs, requestTimeoutMs, userAgent, transportPref,
    /// rtspVersion, mediaSourceKind, mediaSourceIp, udpPortLow, udpPortHigh, sndbuf, connectTo,
    /// undeliveredTimeoutMs)`
    /// — run OPTIONS/DESCRIBE/SETUP for H.264 media/PLAY; return a `JniRtspSession`
    /// handle with the session slot holding an `H264DepayConfig`. Ports
    /// `PyRtspClient::connect_h264`.
    fn Java_org_tstrans_rtp_RtspClient_nConnectH264(
        env,
        _class,
        url: JString<'_>,
        auth_user: JString<'_>,
        auth_password: JString<'_>,
        digest_only: jboolean,
        keepalive: jboolean,
        tls_root_certs_pem: JByteArray<'_>,
        keepalive_interval_ms: jlong,
        connect_timeout_ms: jlong,
        request_timeout_ms: jlong,
        user_agent: JString<'_>,
        transport_pref: jint,
        rtsp_version: jint,
        media_source_kind: jint,
        media_source_ip: JByteArray<'_>,
        udp_port_low: jint,
        udp_port_high: jint,
        sndbuf: jint,
        connect_to: JByteArray<'_>,
        undelivered_timeout_ms: jlong,
    ) -> jlong = 0 => {
        let settings = ClientSettings {
            keepalive_interval_ms,
            connect_timeout_ms,
            request_timeout_ms,
            user_agent: &user_agent,
            transport_pref,
            rtsp_version,
            media_source_kind,
            media_source_ip: &media_source_ip,
            udp_port_low,
            udp_port_high,
            sndbuf,
            connect_to: &connect_to,
            undelivered_timeout_ms,
        };
        let Some(builder) = client_builder(
            env,
            &url,
            &auth_user,
            &auth_password,
            digest_only,
            keepalive,
            &settings,
            &tls_root_certs_pem,
        ) else {
            return 0; // exception pending
        };

        // Drive OPTIONS / DESCRIBE / SETUP (H.264 path) / PLAY.
        let result: Result<(RustRtspClient, RustRtspSession, H264DepayConfig), RtspError> =
            (|| {
                let mut client = builder.connect()?;
                let _opts = client.options()?;
                let sdp = client.describe()?;
                let (session, depay_config) = client.setup_h264_auto(&sdp)?;
                let _info = client.play()?;
                Ok((client, session, depay_config))
            })();

        let (client, session, depay_config) = match result {
            Ok(triple) => triple,
            Err(e) => {
                rtsp_error_to_jvm(env, e);
                return 0;
            }
        };

        // Stash the H264DepayConfig in the session slot alongside the data-plane
        // RtspSession. `nIntoH264Receiver` takes both atomically.
        REGISTRY_SESSION.insert(JniRtspSession {
            rtsp_cancel: client.cancel_handle(),
            client: Arc::new(Mutex::new(Some(client))),
            session: Arc::new(Mutex::new(Some(session))),
            torn_down: Arc::new(AtomicBool::new(false)),
            h264_depay_config: Arc::new(Mutex::new(Some(depay_config))),
        }) as jlong
    }
}

jni_native! {
    /// `RtspSession.nPause` — clone the client Arc, lock, `pause()`. Ports
    /// `PyRtspSession::pause`.
    fn Java_org_tstrans_rtp_RtspSession_nPause(env, _class, handle: jlong) = () => {
        session_control(env, handle, |c| c.pause());
    }
}

jni_native! {
    /// `RtspSession.nPlay`. Ports `PyRtspSession::play`.
    fn Java_org_tstrans_rtp_RtspSession_nPlay(env, _class, handle: jlong) = () => {
        session_control(env, handle, |c| c.play().map(|_info| ()));
    }
}

jni_native! {
    /// `RtspSession.nTeardown` — no-op if already torn down, else `teardown()` (the
    /// request timeout bounds the reply wait) and set the flag; the client is kept
    /// for the close. Ports `PyRtspSession::teardown`.
    fn Java_org_tstrans_rtp_RtspSession_nTeardown(env, _class, handle: jlong) = () => {
        // Lease the session and clone the `client`/`torn_down` Arcs out. The registry
        // lease keeps a racing close from freeing the client during the call;
        // `close` atomically takes the resource so a fresh entry here either sees
        // it (Some) or finds it gone (None → IllegalStateException).
        let Some((client, torn)) =
            REGISTRY_SESSION.with(handle as u64, |s| (s.client.clone(), s.torn_down.clone()))
        else {
            crate::error::throw_closed(env, "RtspSession");
            return;
        };
        if torn.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut guard) = client.lock() else {
            throw_poisoned(env);
            return;
        };
        let res = match guard.as_mut() {
            Some(c) => c.teardown(),
            // A concurrent close took and ended the client: the session is torn
            // down, so this returns normally (pause/play throw CLOSED there; a
            // teardown has nothing left to do, and the close's result is silent).
            None => Ok(()),
        };
        torn.store(true, Ordering::Relaxed);
        drop(guard);
        if let Err(e) = res {
            rtsp_error_to_jvm(env, e);
        }
    }
}

/// Shared control-call helper for pause/play. Clones the client Arc, locks, and
/// runs `op`; maps any RtspError. A client a concurrent close took while this
/// call waited for the lock is `CLOSED`, the kind the close gives a call it
/// cancels.
fn session_control(
    env: &mut Env,
    handle: jlong,
    op: impl FnOnce(&mut RustRtspClient) -> Result<(), RtspError>,
) {
    let Some(client) = REGISTRY_SESSION.with(handle as u64, |s| s.client.clone()) else {
        crate::error::throw_closed(env, "RtspSession");
        return;
    };
    let Ok(mut guard) = client.lock() else {
        throw_poisoned(env);
        return;
    };
    let res = match guard.as_mut() {
        Some(c) => op(c),
        None => Err(RtspError::LocalCancel),
    };
    drop(guard);
    if let Err(e) = res {
        rtsp_error_to_jvm(env, e);
    }
}

jni_native! {
    /// `RtspSession.nCancelHandle` — a handle on the session's stored cancel, read
    /// under the registry lease only, so it answers while a control call holds the
    /// client. A handle after `teardown()` too; 0 (the Java side throws
    /// IllegalStateException) only for a closed session. Ports
    /// `PyRtspSession::cancel_handle`.
    fn Java_org_tstrans_rtp_RtspSession_nCancelHandle(_env, _class, handle: jlong) -> jlong = 0 => {
        match REGISTRY_SESSION.with(handle as u64, |s| s.rtsp_cancel.clone()) {
            Some(inner) => JniRtspCancel {
                inner: Arc::new(inner),
            }
            .into_handle(),
            None => 0,
        }
    }
}

jni_native! {
    /// `RtspSession.nIntoDemuxReceiver` — take the SETUP-time RtspSession, convert to
    /// an RtpRecvTransport, build a DemuxReceiver handle. Double-consume →
    /// RtspException(CLOSED) + 0. Ports `PyRtspSession::into_demux_receiver`.
    #[allow(clippy::too_many_arguments)]
    fn Java_org_tstrans_rtp_RtspSession_nIntoDemuxReceiver(
        env,
        _class,
        handle: jlong,
        with_config: jboolean,
        strict: jint,
        pes_cap_per_pid: jlong,
        pes_cap_total: jlong,
        cfi: jboolean,
        av1: jint,
        au_cell_cap: jlong,
        lenient_psi: jboolean,
        sync_buf_cap: jlong,
        unwrap_timestamps: jboolean,
    ) -> jlong = 0 => {
        // Lease the session and clone the data-plane `session` Arc out. `None`
        // (absent/closed) → IllegalStateException.
        let Some(session_slot) = REGISTRY_SESSION.with(handle as u64, |s| s.session.clone()) else {
            crate::error::throw_closed(env, "RtspSession");
            return 0;
        };
        // Take the data-plane RtspSession; double-consume = CLOSED.
        let session = {
            let Ok(mut guard) = session_slot.lock() else {
                throw_poisoned(env);
                return 0;
            };
            match guard.take() {
                Some(sess) => sess,
                None => {
                    throw_rtsp(
                        env,
                        BindingErrorKind::Closed,
                        "RtspSession.intoDemuxReceiver: already consumed",
                    );
                    return 0;
                }
            }
        };
        let transport = session.into_recv_transport();
        let opts: Option<DemuxerConfig> = if with_config {
            let Some(cfg) = build_demux_config_from_args(
                env,
                strict,
                pes_cap_per_pid,
                pes_cap_total,
                cfi,
                av1,
                au_cell_cap,
                lenient_psi,
                sync_buf_cap,
                unwrap_timestamps,
            ) else {
                return 0;
            };
            Some(cfg)
        } else {
            None
        };
        match demux_receiver_handle_from_transport(transport, opts) {
            Ok(h) => h,
            Err(e) => {
                let _ = env.throw_new(FindClass(jni_str!("java/lang/RuntimeException")), JNIString::from(e.detail));
                0
            }
        }
    }
}

/// End a session's client with `RtspClient::close()`: TEARDOWN when a session is
/// open, under one 500 ms bound with the reply awaited, then up to 2 s for the
/// client's thread, which closes the control connection. Runs whether or not
/// `teardown()` ran before (then it writes nothing and only waits for the
/// thread). The result is discarded: every close is silent, `teardown()` is the
/// call that reports. The client is taken out of its mutex and closed outside it.
///
/// A control call parked on another thread holds the mutex for up to the request
/// timeout: the stored cancel fires first (a call waiting for its reply ends
/// `CLOSED` at its next ~100 ms poll), then the close runs on the cancelled client,
/// so its TEARDOWN's reply is not awaited. An idle close does not cancel first, so an accepted
/// TEARDOWN still ends a live interleaved receiver with end of stream.
///
/// This is not the push session's rule (a cancel only for a call that may park):
/// every call that holds a pull client can wait on the network, and the pull
/// session's getters (`cancelHandle`, `isTornDown`) read the registry, never this
/// lock. A poisoned client is still taken and closed.
pub(super) fn close_client(
    client: &Mutex<Option<RustRtspClient>>,
    cancel: &RustRtspCancel,
    torn_down: &AtomicBool,
) {
    let taken = match client.try_lock() {
        Ok(mut guard) => guard.take(),
        Err(TryLockError::WouldBlock) => {
            cancel.cancel();
            client.lock().unwrap_or_else(PoisonError::into_inner).take()
        }
        Err(TryLockError::Poisoned(p)) => p.into_inner().take(),
    };
    if let Some(c) = taken {
        let _ = c.close();
    }
    torn_down.store(true, Ordering::Relaxed);
}

jni_native! {
    /// `RtspSession.nIntoH264Receiver` — CONSUMING native (the Java caller zeroed
    /// its handle via `consumeHandle()` BEFORE this call — NativeHandle contract
    /// item 3, same shape as srt `Socket.nIntoSender`). Takes the whole
    /// `JniRtspSession` slot out of the registry (the Java wrapper will never call
    /// `nClose` again, so a leased lookup here would leak the slot forever):
    ///
    /// - success: converts the data plane into an `H264Receiver` and moves the
    ///   control plane (`RtspClient` + `torn_down` flag) into the receiver's slot
    ///   so the RTSP control connection + keepalive stay alive while AUs flow;
    ///   `H264Receiver.nClose` then closes the client ([`close_client`]).
    /// - failure → the client is closed ([`close_client`]) and the session is
    ///   consumed either way
    ///   (mirrors `Socket`'s "consumed even if the config is rejected"
    ///   semantics): a data plane already consumed by `nIntoDemuxReceiver` is
    ///   `RtspException(CLOSED)` — checked FIRST, so it is CLOSED on both session
    ///   types — and a fresh plain-`nConnect` session is
    ///   `RtspException(PROTOCOL)`.
    ///
    /// Ports `PyRtspSession::into_h264_receiver` (Python keeps its session object
    /// alive instead; the consumption asymmetry is a deliberate JVM adjudication).
    fn Java_org_tstrans_rtp_RtspSession_nIntoH264Receiver(
        env,
        _class,
        handle: jlong,
    ) -> jlong = 0 => {
        // Step 1: take the session out of its registry (atomic; idempotent).
        // `None` = already closed/consumed → the Java caller zeroed its field,
        // so this is a stale call racing a concurrent close/consume.
        let Some(slot) = REGISTRY_SESSION.close(handle as u64) else {
            crate::error::throw_closed(env, "RtspSession");
            return 0;
        };

        // Step 2: take the data-plane RtspSession. None = already consumed by
        // `nIntoDemuxReceiver` → CLOSED. Checked BEFORE the H.264 config so a
        // consumed MP2T session is not misreported as PROTOCOL.
        // Taken here, before the fallible `into_h264_receiver` call
        // (prevents a double free — mirrors Python's `guard.take()` before
        // conversion); the whole slot is consumed on every outcome anyway.
        let session = {
            let taken = match slot.session.lock() {
                Ok(mut g) => g.take(),
                Err(_) => {
                    // The session is consumed: end its client before throwing.
                    close_client(&slot.client, &slot.rtsp_cancel, &slot.torn_down);
                    throw_poisoned(env);
                    return 0;
                }
            };
            match taken {
                Some(sess) => sess,
                None => {
                    close_client(&slot.client, &slot.rtsp_cancel, &slot.torn_down);
                    throw_rtsp(
                        env,
                        BindingErrorKind::Closed,
                        "RtspSession.intoH264Receiver: data plane already consumed",
                    );
                    return 0;
                }
            }
        };

        // Step 3: take the H264DepayConfig. None = wrong path (plain connect).
        // The session is consumed even on failure: close its client before
        // throwing.
        let depay_config = {
            let taken = match slot.h264_depay_config.lock() {
                Ok(mut g) => g.take(),
                Err(_) => {
                    close_client(&slot.client, &slot.rtsp_cancel, &slot.torn_down);
                    throw_poisoned(env);
                    return 0;
                }
            };
            match taken {
                Some(cfg) => cfg,
                None => {
                    close_client(&slot.client, &slot.rtsp_cancel, &slot.torn_down);
                    throw_rtsp(
                        env,
                        BindingErrorKind::RtspProtocol,
                        "RtspSession.intoH264Receiver: session was not created by \
                         connectH264()",
                    );
                    return 0;
                }
            }
        };

        // Step 4: convert — infallible on valid SETUP-succeeded paths.
        let receiver = session.into_h264_receiver(depay_config);

        // Step 5: register, moving the control plane into the receiver's slot so
        // the control connection + keepalive outlive this (consumed) session.
        super::h264_receiver::h264_receiver_handle_from_rtsp_session(
            receiver,
            super::h264_receiver::JniRtspControl {
                client: slot.client,
                rtsp_cancel: slot.rtsp_cancel,
                torn_down: slot.torn_down,
            },
        )
    }
}

jni_native! {
    /// `RtspSession.nIsTornDown`. Ports `PyRtspSession::is_torn_down`.
    fn Java_org_tstrans_rtp_RtspSession_nIsTornDown(
        _env,
        _class,
        handle: jlong,
    ) -> jboolean = false => {
        // Absent/closed reads as torn down (true). A live session reads its atomic flag.
        REGISTRY_SESSION
            .with(handle as u64, |s| {
                s.torn_down.load(Ordering::Relaxed)
            })
            .unwrap_or(true)
    }
}

jni_native! {
    /// `RtspSession.nClose` — close the client ([`close_client`]: silent, bounded),
    /// then free the box.
    fn Java_org_tstrans_rtp_RtspSession_nClose(_env, _class, handle: jlong) = () => {
        // Atomic + idempotent: only the winning close gets the session back; a
        // second close finds the id gone → no-op.
        if let Some(b) = REGISTRY_SESSION.close(handle as u64) {
            close_client(&b.client, &b.rtsp_cancel, &b.torn_down);
        }
    }
}

jni_native! {
    /// `org.tstrans.internal.PanicProbe.nPoisonRtspSession(long)`: panic while
    /// holding the session's client and data-plane locks, as a bug in a call would,
    /// so all three are poisoned. Test-only (`jni-test-hooks`).
    #[cfg(feature = "jni-test-hooks")]
    fn Java_org_tstrans_internal_PanicProbe_nPoisonRtspSession(env, _class, handle: jlong) = () => {
        let Some((client, session, depay)) = REGISTRY_SESSION.with(handle as u64, |s| {
            (s.client.clone(), s.session.clone(), s.h264_depay_config.clone())
        }) else {
            crate::error::throw_closed(env, "RtspSession");
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _c = client.lock();
            let _s = session.lock();
            let _d = depay.lock();
            panic!("a panic inside an RTSP session call, for a test");
        }));
    }
}
