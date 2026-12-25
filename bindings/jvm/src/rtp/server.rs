//! `org.tstrans.rtp` RTSP SERVER JNI surface — `RtspServer`, `MountHandle`,
//! `RtspServerCancelHandle`, and the publisher-role server methods
//! (`addPublishMount` / `nextPublisher` / `removeMount`; the `PublishMount`
//! natives are in `publish.rs`). Ports tst-py's
//! `bindings/python/src/rtp/server.rs`. The underlying
//! `tst_rtp::rtsp::server::RtspServer` owns a tokio Runtime; it is held, behind
//! an `Arc`, in a per-type leased [`HandleRegistry`] (not a raw box), and there
//! is no JNI-side async handling.

use crate::jutil::FindClass;
use crate::panic::jni_native;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use jni::Env;
use jni::jni_str;
use jni::objects::{
    JBooleanArray, JByteArray, JIntArray, JLongArray, JObject, JObjectArray, JString,
};
use jni::strings::JNIString;
use jni::sys::{jboolean, jbyteArray, jint, jlong};
use secrecy::SecretString;

use tst_core::mpegts::common::Pts90khz;
use tst_core::mpegts::mux::{
    AudioStreamHandle, DataStreamHandle, KlvStreamHandle, SubtitleStreamHandle, VideoStreamHandle,
};
use tst_pipeline::binding::BindingErrorKind;
use tst_rtp::RtspServer as RustRtspServer;
use tst_rtp::RtspServerBuilder;
use tst_rtp::RtspServerCancelHandle as RustServerCancel;
use tst_rtp::error::RtspServerError;
use tst_rtp::rtsp::server::mount::{MountHandle as RustMountHandle, MountKind};

use crate::handle::HandleRegistry;
use crate::jutil::{checked_u8, read_bytes, socket_addr_array};
use crate::mpegts::muxer::build_muxer_config_from_arrays;

use super::errors::{mount_error_to_jvm, server_error_to_jvm, throw_rtsp};

/// Boxed behind `org.tstrans.rtp.RtspServerCancelHandle.handle`. Wraps tst-rtp's
/// `RtspServerCancelHandle` (Clone; owns its own `Arc<AtomicBool>` flag, so it is
/// independent of the `RtspServer` lifetime).
pub(super) struct JniRtspServerCancel {
    pub(super) inner: RustServerCancel,
}

/// Per-type leased-handle registry for `org.tstrans.rtp.RtspServerCancelHandle`.
/// A cancel target (no parked op to wake) — register with `insert` (cancel = None).
static REGISTRY_CANCEL: LazyLock<HandleRegistry<JniRtspServerCancel>> =
    LazyLock::new(HandleRegistry::new);

impl JniRtspServerCancel {
    pub(super) fn into_handle(self) -> jlong {
        REGISTRY_CANCEL.insert(self) as jlong
    }
}

jni_native! {
    /// Fire the HARD cancel. Guards a closed (zero) handle.
    fn Java_org_tstrans_rtp_RtspServerCancelHandle_nCancel(env, _class, handle: jlong) = () => {
        if REGISTRY_CANCEL
            .with(handle as u64, |c| c.inner.cancel())
            .is_none()
        {
            crate::error::throw_closed(env, "RtspServerCancelHandle");
        }
    }
}

jni_native! {
    /// Report whether the flag was flipped. Guards a closed handle.
    fn Java_org_tstrans_rtp_RtspServerCancelHandle_nIsCancelled(
        env,
        _class,
        handle: jlong,
    ) -> jboolean = false => {
        // A cancel target is never "parked", so `try_with` never reports `Locked`;
        // treat `Locked`/`Taken` as closed.
        match REGISTRY_CANCEL.try_with(handle as u64, |c| c.inner.is_cancelled()) {
            crate::handle::TryWith::Ran(v) => v,
            _ => {
                crate::error::throw_closed(env, "RtspServerCancelHandle");
                false
            }
        }
    }
}

jni_native! {
    /// Free the boxed cancel handle.
    fn Java_org_tstrans_rtp_RtspServerCancelHandle_nClose(_env, _class, handle: jlong) = () => {
        // Atomic + idempotent drop.
        let _ = REGISTRY_CANCEL.close(handle as u64);
    }
}

// ---------------------------------------------------------------------------
// RtspServer lifecycle.
// ---------------------------------------------------------------------------

/// The server behind an `Arc`: `nNextPublisher` clones it out of a short lease
/// and parks with no registry lock held, so `close`, `stats` and every other
/// server native stay answerable while it waits. Every server method takes
/// `&self`.
type ServerInner = Arc<RustRtspServer>;

/// Per-type leased-handle registry for `org.tstrans.rtp.RtspServer`. Registered
/// with a cancel hook (a HARD cancel via the server's own independent
/// `RtspServerCancelHandle`) that the registry's `close` fires before it takes
/// the resource. `nClose` runs the graceful `stop()` under a lease first, so
/// the hook reaches an already-stopped server; on its own the hard cancel ends
/// the server through the watcher task the server spawned at build (sessions,
/// listener, publish mounts' application transports, a parked
/// `next_publisher`), with no Notice 5402.
static REGISTRY_SERVER: LazyLock<HandleRegistry<ServerInner>> = LazyLock::new(HandleRegistry::new);

/// Read a nullable JString → Ok(None) for null, Ok(Some) for a read
/// string. A get_string FAILURE (invalid reference — distinct from
/// null) throws RuntimeException and returns Err so the native aborts
/// instead of treating the value as unset (which for the TLS paths
/// would silently start a plaintext server).
fn jstring_opt(env: &mut Env, s: &JString) -> Result<Option<String>, ()> {
    if s.is_null() {
        return Ok(None);
    }
    match s.try_to_string(env) {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                JNIString::from(e.to_string()),
            );
            Err(())
        }
    }
}

jni_native! {
    /// `RtspServer.nStart(...)` — build the RtspServerBuilder from config primitives,
    /// build()+start(). Returns a `Box<RtspServer>` handle, or 0 with a pending exception.
    /// `authScheme`: -1 none / 0 basic / 1 digest-md5 / 2 digest-sha256.
    /// `allowUdpMedia`: -1 unset (decided by the bind's scheme) / 0 no / 1 yes.
    /// `maxReaders`: -1 unset (no reader cap).
    #[allow(clippy::too_many_arguments)]
    fn Java_org_tstrans_rtp_RtspServer_nStart<'local>(
        env,
        _class,
        bind_addr: JString<'local>,
        max_sessions: jlong,
        max_readers: jlong,
        session_timeout_secs: jlong,
        fanout_capacity: jlong,
        graceful_shutdown_drain_ms: jlong,
        auth_scheme: jint,
        auth_realm: JString<'local>,
        auth_user: JString<'local>,
        auth_password: JString<'local>,
        tls_cert: JString<'local>,
        tls_key: JString<'local>,
        accept_unregistered_publishers: jboolean,
        end_publish_mount_on_publisher_exit: jboolean,
        publish_idle_timeout_ms: jlong,
        allow_udp_media: jint,
        accept_digest_without_qop: jboolean,
        undelivered_timeout_ms: jlong,
        write_timeout_ms: jlong,
        publisher_recv_buffer: jlong,
        reader_send_buffer: jlong,
        def_pub_kind: jint,
        def_pub_status: jint,
        def_pub_users: JObjectArray<'local>,
        def_pub_passwords: JObjectArray<'local>,
        def_read_kind: jint,
        def_read_status: jint,
        def_read_users: JObjectArray<'local>,
        def_read_passwords: JObjectArray<'local>,
    ) -> jlong = 0 => {
        let bind: String = match bind_addr.try_to_string(env) {
            Ok(s) => s,
            Err(e) => {
                let _ = env.throw_new(FindClass(jni_str!("java/lang/RuntimeException")), JNIString::from(e.to_string()));
                return 0;
            }
        };
        // Mirror ServerConfigExtract: prepend rtsp:// if no scheme present.
        let bind_is_rtsps = bind.starts_with("rtsps://");
        let bind_url = if bind.starts_with("rtsp://") || bind_is_rtsps {
            bind
        } else {
            format!("rtsp://{bind}")
        };

        // Read auth strings up front (avoids borrowing env inside the build closure).
        // A failed read aborts the start: taken as "", a password the JVM could not
        // hand over would start the server with an empty one.
        let auth = if auth_scheme >= 0 {
            let Ok(realm) = jstring_opt(env, &auth_realm) else { return 0 };
            let Ok(user) = jstring_opt(env, &auth_user) else { return 0 };
            let Ok(pass) = jstring_opt(env, &auth_password) else { return 0 };
            Some((
                auth_scheme,
                realm.unwrap_or_default(),
                user.unwrap_or_default(),
                pass.unwrap_or_default(),
            ))
        } else {
            None
        };

        // `def_pub_kind == -1`: no default rule configured.
        let default_rule = if def_pub_kind < 0 {
            None
        } else {
            match super::mount_rules::read_rule(
                env, def_pub_kind, def_pub_status, &def_pub_users, &def_pub_passwords,
                def_read_kind, def_read_status, &def_read_users, &def_read_passwords,
            ) {
                Some(r) => Some(r),
                None => return 0,
            }
        };

        let cert = match jstring_opt(env, &tls_cert) {
            Ok(v) => v,
            Err(()) => return 0,
        };
        let key = match jstring_opt(env, &tls_key) {
            Ok(v) => v,
            Err(()) => return 0,
        };
        let tls_paths = match (cert, key) {
            (Some(c), Some(k)) => Some((c, k)),
            (None, None) => None,
            // Java build() enforces both-or-neither; reaching here means a
            // caller bypassed the config type. Refuse rather than guess.
            _ => {
                throw_rtsp(
                    env,
                    BindingErrorKind::RtspTls,
                    "tlsCert and tlsKey must be set together",
                );
                return 0;
            }
        };

        // Fail fast: TLS paths on a non-rtsps bind. tst-rtp's start() now
        // refuses this too (RtspServerError::Tls), and Java's build()
        // enforces it earlier still with a clearer error; this JNI check
        // is the defensive twin for a caller that bypasses the config type.
        if tls_paths.is_some() && !bind_is_rtsps {
            throw_rtsp(
                env,
                BindingErrorKind::RtspTls,
                "tlsCert/tlsKey require an explicit rtsps:// bind address \
                 (a plaintext rtsp:// bind is refused)",
            );
            return 0;
        }

        let built: Result<RustRtspServer, RtspServerError> = (|| {
            let mut builder = RtspServerBuilder::new(&bind_url)?;
            builder
                .max_sessions(max_sessions.max(0) as usize)
                .session_timeout(Duration::from_secs(session_timeout_secs.max(0) as u64))
                .fanout_capacity(fanout_capacity.max(0) as usize)
                .graceful_shutdown_drain(Duration::from_millis(
                    graceful_shutdown_drain_ms.max(0) as u64
                ))
                .accept_unregistered_publishers(accept_unregistered_publishers)
                .end_publish_mount_on_publisher_exit(end_publish_mount_on_publisher_exit);
            if max_readers >= 0 {
                builder.max_readers(max_readers as usize);
            }
            if allow_udp_media >= 0 {
                builder.allow_udp_media(allow_udp_media > 0);
            }
            builder.accept_digest_without_qop(accept_digest_without_qop);
            if undelivered_timeout_ms > 0 {
                builder.undelivered_timeout(Duration::from_millis(undelivered_timeout_ms as u64));
            }
            if write_timeout_ms > 0 {
                builder.write_timeout(Duration::from_millis(write_timeout_ms as u64));
            }
            builder.publisher_recv_buffer(publisher_recv_buffer.max(0) as u64);
            builder.reader_send_buffer(reader_send_buffer.max(0) as u64);
            if publish_idle_timeout_ms > 0 {
                builder.publish_idle_timeout(Duration::from_millis(publish_idle_timeout_ms as u64));
            }
            if let Some((scheme, realm, user, pass)) = auth.as_ref() {
                let secret = SecretString::from(pass.clone());
                match scheme {
                    0 => {
                        builder.auth_basic(realm, user, secret);
                    }
                    1 => {
                        builder.auth_digest_md5(realm, user, secret);
                    }
                    _ => {
                        builder.auth_digest_sha256(realm, user, secret);
                    }
                }
            }
            if let Some(rule) = default_rule.as_ref() {
                builder.default_mount_rule(rule.clone());
            }
            if let Some((cert, key)) = tls_paths.as_ref() {
                builder.tls_cert(
                    std::path::PathBuf::from(cert),
                    std::path::PathBuf::from(key),
                );
            }
            let server = builder.build()?;
            server.start()?;
            Ok(server)
        })();

        let server = match built {
            Ok(s) => s,
            Err(e) => {
                server_error_to_jvm(env, e);
                return 0;
            }
        };

        // The cancel hook drives a HARD cancel via the server's own independent
        // `RtspServerCancelHandle` (own Arc<AtomicBool>), wiring `close` to wake any
        // racing server op before the resource is taken for teardown.
        let cancel = server.cancel_handle();
        REGISTRY_SERVER
            .insert_with_cancel(Arc::new(server), Some(Box::new(move || cancel.cancel())))
            as jlong
    }
}

jni_native! {
    /// `RtspServer.nMountRules(handle)` — a registered clone of the server's live
    /// rules table, or 0 with `IllegalStateException` pending when the server is closed.
    fn Java_org_tstrans_rtp_RtspServer_nMountRules(env, _class, handle: jlong) -> jlong = 0 => {
        with_server(env, handle, |s| super::mount_rules::register(s.mount_rules())).unwrap_or(0)
    }
}

/// Lease the server for `handle` and run `f` on it under the entry's resource
/// lock. `None` (absent/closed) → throw `IllegalStateException` (the caller maps
/// `None` to its own default return). Every server method takes `&self`.
fn with_server<R>(env: &mut Env, handle: jlong, f: impl FnOnce(&ServerInner) -> R) -> Option<R> {
    match REGISTRY_SERVER.with(handle as u64, |s| f(s)) {
        Some(r) => Some(r),
        None => {
            crate::error::throw_closed(env, "RtspServer");
            None
        }
    }
}

/// Like [`with_server`] but POISONS the entry if `f` panics (drop the torn
/// server + remove the entry, re-raising so the outer `jni_catch` still throws;
/// a later op then leases `None` → `IllegalStateException`). Use ONLY for the
/// mutating server natives (`stop`, `add_*_mount`, `remove_mount`); getters stay on the
/// non-poisoning [`with_server`]. `RtspServer`'s `Drop` is the hard-cancel +
/// runtime-shutdown path (NOT the graceful `stop()`), so poisoning a torn
/// mutator drops the registry's `Arc` without a double-panic-in-Drop hazard (a
/// `nNextPublisher` still parked holds its own clone until its current wait
/// slice ends; it then finds the entry gone, drops the clone, which runs
/// `Drop`, and ends with `RtspException(CLOSED)`).
///
/// # Mixed-use poisoning contract
///
/// Poisoning the server drops its `REGISTRY_SERVER` entry and shuts down its tokio
/// runtime via `Drop`. [`MountHandle`](super::server)s already created from this
/// server live in the **separate** `REGISTRY_MOUNT` and are **not** poisoned at
/// that point. After a server-side panic, those handles remain leasable: once the
/// server is dropped their next `push*` or `flush` returns `MountError::Closed`
/// (`RtspException(CLOSED)`, as after any server end) and `reset_stats` still
/// runs, rather than throwing an `IllegalStateException`
/// at server-invalidation time. This is **memory-safe** (no use-after-free; the
/// `Arc`-shared mount wrapper outlives the server's runtime). The failure surfaces at
/// the next mount operation rather than at poison time. This scenario requires an
/// internal panic mid-mutation, which is rare in normal operation. The gap is
/// documented here and in the Java Javadoc on `RtspServer` / `MountHandle`.
fn with_server_poisoning<R>(
    env: &mut Env,
    handle: jlong,
    f: impl FnOnce(&ServerInner) -> R,
) -> Option<R> {
    // `with_poisoning` takes `&mut T`; the server methods take `&self`, so re-borrow.
    match REGISTRY_SERVER.with_poisoning(handle as u64, |s| f(s)) {
        Some(r) => Some(r),
        None => {
            crate::error::throw_closed(env, "RtspServer");
            None
        }
    }
}

jni_native! {
    /// `RtspServer.nStats(handle)` → ServerStats record, or null on a JNI builder error.
    fn Java_org_tstrans_rtp_RtspServer_nStats<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JObject<'local> = JObject::null() => {
        let Some(s) = with_server(env, handle, |server| server.stats()) else {
            return JObject::null();
        };
        crate::generated::stats_rtp::build_server_stats(env, &s).unwrap_or_else(|_| JObject::null())
    }
}

jni_native! {
    /// `RtspServer.nLocalAddr(handle)` → the bound address as `NativeAddr`
    /// bytes, or null before bind.
    fn Java_org_tstrans_rtp_RtspServer_nLocalAddr<'local>(
        env,
        _class,
        handle: jlong,
    ) -> jbyteArray = std::ptr::null_mut() => {
        let Some(addr) = with_server(env, handle, |server| server.local_addr()) else {
            return std::ptr::null_mut();
        };
        match addr {
            Some(addr) => socket_addr_array(env, addr),
            None => std::ptr::null_mut(),
        }
    }
}

jni_native! {
    /// `RtspServer.nStop(handle)` — graceful shutdown; the builder's
    /// graceful_shutdown_drain governs the window.
    fn Java_org_tstrans_rtp_RtspServer_nStop(env, _class, handle: jlong) = () => {
        let Some(res) = with_server_poisoning(env, handle, |server| server.stop()) else {
            return;
        };
        if let Err(e) = res {
            server_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `RtspServer.nCancelHandle(handle)` → Box<JniRtspServerCancel> handle.
    fn Java_org_tstrans_rtp_RtspServer_nCancelHandle(env, _class, handle: jlong) -> jlong = 0 => {
        // cancel_handle() takes &self and hands back an independent Clone (own
        // Arc<AtomicBool>), so the returned handle survives the server's lifetime.
        with_server(env, handle, |server| {
            JniRtspServerCancel {
                inner: server.cancel_handle(),
            }
            .into_handle()
        })
        .unwrap_or(0)
    }
}

jni_native! {
    /// `RtspServer.nClose(handle)` — the graceful `stop()` `nStop` runs (Notice
    /// 5402 to every session, the configured drain; errors swallowed), then the
    /// registry close: its hook fires the hard cancel, the resource is taken,
    /// and dropping the last `Arc` runs `Drop` (runtime shutdown). Mirrors
    /// tst-py `__exit__`. After an explicit hard cancel the `stop()` takes its
    /// hard-cancel branch: no Notice, no drain.
    ///
    /// The stop runs under a lease, before the hook: a stop after the hook
    /// would find the hard cancel fired and send no Notice. It cannot deadlock
    /// against a parked `nNextPublisher`, which waits on its own `Arc` clone
    /// with no lease held; the stop wakes it (the publish queue's sender is
    /// dropped) and never waits for it.
    fn Java_org_tstrans_rtp_RtspServer_nClose(_env, _class, handle: jlong) = () => {
        let _ = REGISTRY_SERVER.with_poisoning(handle as u64, |server| server.stop());
        // Atomic + idempotent: only the winning close gets the server back. The
        // second `stop()` is the hard-cancel branch, so the publish side is
        // closed when this returns even if the graceful stop above failed.
        if let Some(server) = REGISTRY_SERVER.close(handle as u64) {
            let _ = server.stop();
            drop(server);
        }
    }
}

// ---------------------------------------------------------------------------
// Mount factories (on RtspServer) + MountHandle push surface.
// ---------------------------------------------------------------------------

type MountInner = RustMountHandle;

/// Per-type leased-handle registry for `org.tstrans.rtp.MountHandle`. No cancel
/// hook (push/flush calls don't park indefinitely); `close` just frees the
/// handle wrapper — the mount itself persists in the server until `removeMount`
/// or the server's end.
static REGISTRY_MOUNT: LazyLock<HandleRegistry<MountInner>> = LazyLock::new(HandleRegistry::new);

/// Lease the mount for `handle` and run `f` on it under the entry's resource
/// lock. `None` (absent/closed) → throw `IllegalStateException` (the caller maps
/// `None` to its own default return). Every `MountHandle` method takes `&self`
/// (Arc-shared internally), so concurrent leases from multiple Java threads are
/// sound.
fn with_mount<R>(env: &mut Env, handle: jlong, f: impl FnOnce(&MountInner) -> R) -> Option<R> {
    match REGISTRY_MOUNT.with(handle as u64, |m| f(m)) {
        Some(r) => Some(r),
        None => {
            crate::error::throw_closed(env, "MountHandle");
            None
        }
    }
}

/// Like [`with_mount`] but POISONS the entry if `f` panics (drop the torn mount
/// wrapper + remove the entry, re-raising so the outer `jni_catch` still throws;
/// a later op then leases `None` → `IllegalStateException`). Use ONLY for the
/// mutating mount natives (the `push*`/`flush`/`reset_stats` family); the
/// identity/introspection/handle-accessor getters stay on the non-poisoning
/// [`with_mount`]. `MountHandle`'s `Drop` is benign (the mount persists in the
/// server until it is removed or the server ends), so poisoning a torn push
/// just invalidates the Java `MountHandle` wrapper.
fn with_mount_poisoning<R>(
    env: &mut Env,
    handle: jlong,
    f: impl FnOnce(&MountInner) -> R,
) -> Option<R> {
    // `with_poisoning` takes `&mut T`; every `MountHandle` method takes `&self`.
    match REGISTRY_MOUNT.with_poisoning(handle as u64, |m| f(m)) {
        Some(r) => Some(r),
        None => {
            crate::error::throw_closed(env, "MountHandle");
            None
        }
    }
}

jni_native! {
    /// `RtspServer.nAddUnicastMount(serverHandle, path, ...muxerConfig arrays...)` →
    /// Box<MountHandle> handle, or 0 with a pending RtspException.
    #[allow(clippy::too_many_arguments)]
    fn Java_org_tstrans_rtp_RtspServer_nAddUnicastMount<'local>(
        env,
        _class,
        server_handle: jlong,
        path: JString<'local>,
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
        // Validate the server handle up front (throws if closed); the cfg/path build
        // touches `env`, so the actual `add_mount` is leased separately below.
        if with_server(env, server_handle, |_| ()).is_none() {
            return 0;
        }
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
            Err(()) => return 0, // pending MuxException
        };
        let path_str: String = match path.try_to_string(env) {
            Ok(s) => s,
            Err(e) => {
                let _ = env.throw_new(FindClass(jni_str!("java/lang/RuntimeException")), JNIString::from(e.to_string()));
                return 0;
            }
        };
        // add_mount takes &self; lease the server again and run it under the lock. A
        // server closed between the two leases yields None → IllegalStateException.
        let Some(res) = with_server_poisoning(env, server_handle, |server| {
            server.add_mount(&path_str, cfg)
        }) else {
            return 0;
        };
        match res {
            Ok(mh) => REGISTRY_MOUNT.insert(mh) as jlong,
            Err(e) => {
                server_error_to_jvm(env, e);
                0
            }
        }
    }
}

jni_native! {
    /// `RtspServer.nAddMulticastMount(serverHandle, path, group, port, ttl, iface,
    /// ...muxerConfig arrays...)` → Box<MountHandle> handle, or 0 with a pending
    /// RtspException. Builds the `rtp://group:port?ttl=N[&iface=...]` URL the Rust
    /// `add_multicast_mount` expects (mirror `PyRtspServer::add_multicast_mount`).
    #[allow(clippy::too_many_arguments)]
    fn Java_org_tstrans_rtp_RtspServer_nAddMulticastMount<'local>(
        env,
        _class,
        server_handle: jlong,
        path: JString<'local>,
        group: JString<'local>,
        port: jint,
        ttl: jint,
        iface: JString<'local>,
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
        // Validate the server handle up front (throws if closed); the URL/cfg build
        // touches `env`, so the actual `add_multicast_mount` is leased separately.
        if with_server(env, server_handle, |_| ()).is_none() {
            return 0;
        }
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
            Err(()) => return 0, // pending MuxException
        };
        let path_str: String = match path.try_to_string(env) {
            Ok(s) => s,
            Err(e) => {
                let _ = env.throw_new(FindClass(jni_str!("java/lang/RuntimeException")), JNIString::from(e.to_string()));
                return 0;
            }
        };
        let group_str: String = match group.try_to_string(env) {
            Ok(s) => s,
            Err(e) => {
                let _ = env.throw_new(FindClass(jni_str!("java/lang/RuntimeException")), JNIString::from(e.to_string()));
                return 0;
            }
        };
        // Build the `rtp://<group>:<port>?ttl=N[&iface=...]` URL (mirror tst-py).
        let mut url = format!("rtp://{group_str}:{port}?ttl={ttl}");
        if !iface.is_null()
            && let Ok(i) = iface.try_to_string(env) {
                url.push_str("&iface=");
                url.push_str(&i);
            }
        // add_multicast_mount takes &self; lease the server again and run it under the
        // lock. A server closed between leases yields None → IllegalStateException.
        let Some(res) = with_server_poisoning(env, server_handle, |server| {
            server.add_multicast_mount(&path_str, cfg, &url)
        }) else {
            return 0;
        };
        match res {
            Ok(mh) => REGISTRY_MOUNT.insert(mh) as jlong,
            Err(e) => {
                server_error_to_jvm(env, e);
                0
            }
        }
    }
}

// ── Publisher role: addPublishMount / nextPublisher / removeMount ───────────

/// Read a non-null `JString`; on failure throw `RuntimeException` and return `None`.
fn read_path(env: &mut Env, path: &JString) -> Option<String> {
    match path.try_to_string(env) {
        Ok(s) => Some(s),
        Err(e) => {
            let _ = env.throw_new(
                FindClass(jni_str!("java/lang/RuntimeException")),
                JNIString::from(e.to_string()),
            );
            None
        }
    }
}

jni_native! {
    /// `RtspServer.nAddPublishMount(serverHandle, path)` → `PublishMount` handle, or
    /// 0 with a pending `RtspException` (`MOUNT` for an invalid or duplicate path,
    /// `CLOSED` once stopped).
    fn Java_org_tstrans_rtp_RtspServer_nAddPublishMount<'local>(
        env,
        _class,
        server_handle: jlong,
        path: JString<'local>,
    ) -> jlong = 0 => {
        let Some(path_str) = read_path(env, &path) else {
            return 0;
        };
        let Some(res) = with_server_poisoning(env, server_handle, |server| {
            server.add_publish_mount(&path_str)
        }) else {
            return 0;
        };
        match res {
            Ok(h) => super::publish::publish_mount_handle(h),
            Err(e) => {
                server_error_to_jvm(env, e);
                0
            }
        }
    }
}

jni_native! {
    /// `RtspServer.nAddPublishMountWith(serverHandle, path, endOnPublisherExit)`:
    /// as `nAddPublishMount`, with the per-mount option as `-1` inherit / `0` off /
    /// `1` on.
    fn Java_org_tstrans_rtp_RtspServer_nAddPublishMountWith<'local>(
        env,
        _class,
        server_handle: jlong,
        path: JString<'local>,
        end_on_publisher_exit: jint,
    ) -> jlong = 0 => {
        let Some(path_str) = read_path(env, &path) else {
            return 0;
        };
        let mut options = tst_rtp::PublishMountConfig::new();
        if end_on_publisher_exit >= 0 {
            options = options.end_on_publisher_exit(end_on_publisher_exit != 0);
        }
        let Some(res) = with_server_poisoning(env, server_handle, |server| {
            server.add_publish_mount_with(&path_str, options)
        }) else {
            return 0;
        };
        match res {
            Ok(h) => super::publish::publish_mount_handle(h),
            Err(e) => {
                server_error_to_jvm(env, e);
                0
            }
        }
    }
}

/// Longest single wait inside `nNextPublisher`; the server is re-leased
/// between slices.
const NEXT_PUBLISHER_SLICE: Duration = Duration::from_secs(1);

jni_native! {
    /// `RtspServer.nNextPublisher(serverHandle, timeoutMs)` → the next on-demand
    /// `PublishMount` handle, `0` on a timeout, or 0 with a pending
    /// `RtspException(CLOSED)` once the server stops (including while it waited).
    ///
    /// The wait runs WITHOUT the registry lease: the server's `Arc` is cloned out
    /// under a short lease and the lease is released before `next_publisher`
    /// parks. Holding it would block `stop()` and `close()` (which must take
    /// the resource) and every other server native for the whole wait. The
    /// wake itself needs no lease: `next_publisher` sees a stop or the hard
    /// cancel within 100 ms.
    ///
    /// The wait runs in slices of at most [`NEXT_PUBLISHER_SLICE`], dropping the
    /// clone and re-leasing the server between slices. A registry entry that went
    /// away without a `stop()` (a poisoned mutator drops only the registry's
    /// `Arc`) therefore ends the call with `RtspException(CLOSED)` within one
    /// slice, instead of the clone keeping the server alive for the whole
    /// timeout.
    fn Java_org_tstrans_rtp_RtspServer_nNextPublisher(
        env,
        _class,
        server_handle: jlong,
        timeout_ms: jlong,
    ) -> jlong = 0 => {
        let Some(mut server) = with_server(env, server_handle, Arc::clone) else {
            return 0;
        };
        // Java validates `timeoutMs >= 0`; `max(0)` only guards a bypass.
        // `None` only if the deadline does not fit an `Instant`; then the call
        // waits until a publisher arrives or the server ends.
        let deadline = Instant::now().checked_add(Duration::from_millis(timeout_ms.max(0) as u64));
        loop {
            let slice = match deadline {
                Some(d) => d
                    .saturating_duration_since(Instant::now())
                    .min(NEXT_PUBLISHER_SLICE),
                None => NEXT_PUBLISHER_SLICE,
            };
            match server.next_publisher(slice) {
                Ok(Some(h)) => return super::publish::publish_mount_handle(h),
                Ok(None) => {}
                Err(e) => {
                    server_error_to_jvm(env, e);
                    return 0;
                }
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return 0;
            }
            // Drop this call's clone before re-leasing, so a server whose
            // registry entry is gone is not kept alive by the wait itself.
            drop(server);
            match REGISTRY_SERVER.with(server_handle as u64, |s| Arc::clone(s)) {
                Some(s) => server = s,
                None => {
                    server_error_to_jvm(env, RtspServerError::Shutdown);
                    return 0;
                }
            }
        }
    }
}

jni_native! {
    /// `RtspServer.nRemoveMount(serverHandle, path)` — remove a mount of any kind.
    /// `RtspException(MOUNT)` when no mount is registered at `path`, `CLOSED` once
    /// stopped. Blocks for the Notice 5402 writes to the mount's sessions (bounded
    /// at 1 s per session).
    fn Java_org_tstrans_rtp_RtspServer_nRemoveMount<'local>(
        env,
        _class,
        server_handle: jlong,
        path: JString<'local>,
    ) = () => {
        let Some(path_str) = read_path(env, &path) else {
            return;
        };
        let Some(res) =
            with_server_poisoning(env, server_handle, |server| server.remove_mount(&path_str))
        else {
            return;
        };
        if let Err(e) = res {
            server_error_to_jvm(env, e);
        }
    }
}

// ── MountHandle: identity / introspection ──────────────────────────────────

jni_native! {
    /// `MountHandle.nMountPath(handle)` → registered mount path string.
    fn Java_org_tstrans_rtp_MountHandle_nMountPath<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JString<'local> = JString::null() => {
        let Some(path) = with_mount(env, handle, |inner| inner.mount_path().to_owned()) else {
            return JString::null();
        };
        env.new_string(path)
            .unwrap_or_else(|_| JString::null())
    }
}

jni_native! {
    /// `MountHandle.nPeerCount(handle)` → live subscriber count.
    fn Java_org_tstrans_rtp_MountHandle_nPeerCount(env, _class, handle: jlong) -> jlong = 0 => {
        with_mount(env, handle, |inner| inner.peer_count() as jlong).unwrap_or(0)
    }
}

jni_native! {
    /// `MountHandle.nMountKind(handle)` → "unicast" / "multicast" / "unknown".
    fn Java_org_tstrans_rtp_MountHandle_nMountKind<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JString<'local> = JString::null() => {
        let Some(kind) = with_mount(env, handle, |inner| match inner.mount_kind() {
            MountKind::Unicast => "unicast",
            MountKind::Multicast { .. } => "multicast",
            _ => "unknown",
        }) else {
            return JString::null();
        };
        env.new_string(kind)
            .unwrap_or_else(|_| JString::null())
    }
}

jni_native! {
    /// `MountHandle.nStats(handle)` → MountStats record, or null on a JNI builder error.
    fn Java_org_tstrans_rtp_MountHandle_nStats<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JObject<'local> = JObject::null() => {
        let Some(s) = with_mount(env, handle, |inner| inner.stats()) else {
            return JObject::null();
        };
        crate::generated::stats_rtp::build_mount_stats(env, &s).unwrap_or_else(|_| JObject::null())
    }
}

// ── MountHandle: push family — single-stream variants ───────────────────────

jni_native! {
    /// `MountHandle.nPushVideo(handle, nal, pts, keyFrame)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushVideo<'local>(
        env,
        _class,
        handle: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(buf) = read_bytes(env, &nal) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_video(&buf, Pts90khz::new(pts), key_frame)
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushVideoWithDts(handle, nal, pts, dts, keyFrame)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushVideoWithDts<'local>(
        env,
        _class,
        handle: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        dts: jlong,
        key_frame: jboolean,
    ) = () => {
        let Some(buf) = read_bytes(env, &nal) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_video_with_dts(&buf, Pts90khz::new(pts), Pts90khz::new(dts), key_frame)
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushKlv(handle, klv, pts, metadataServiceId)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushKlv<'local>(
        env,
        _class,
        handle: jlong,
        klv: JByteArray<'local>,
        pts: jlong,
        metadata_service_id: jint,
    ) = () => {
        let Ok(service_id) = checked_u8(env, i64::from(metadata_service_id), "metadataServiceId")
        else {
            return; // IllegalArgumentException pending
        };
        let Some(buf) = read_bytes(env, &klv) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_klv(&buf, Pts90khz::new(pts), service_id)
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushAudio(handle, frames, pts)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushAudio<'local>(
        env,
        _class,
        handle: jlong,
        frames: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(buf) = read_bytes(env, &frames) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_audio(&buf, Pts90khz::new(pts))
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushSubtitle(handle, pts, payload)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushSubtitle<'local>(
        env,
        _class,
        handle: jlong,
        pts: jlong,
        payload: JByteArray<'local>,
    ) = () => {
        let Some(buf) = read_bytes(env, &payload) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_subtitle(&buf, Pts90khz::new(pts))
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushData(handle, data, pts)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushData<'local>(
        env,
        _class,
        handle: jlong,
        data: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(buf) = read_bytes(env, &data) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_data(&buf, Pts90khz::new(pts))
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

// ── MountHandle: push family — handle-targeted variants ─────────────────────

jni_native! {
    /// `MountHandle.nPushVideoTo(handle, streamHandleRaw, nal, pts, keyFrame)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushVideoTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        nal: JByteArray<'local>,
        pts: jlong,
        key_frame: jboolean,
    ) = () => {
        // MountHandle has no transport concept — a forged handle is a MOUNT error
        // (DIFFERS from MuxSender, which maps forged handles to RtpException(TRANSPORT)).
        let Some(h) = u32::try_from(stream_handle_raw)
            .ok()
            .and_then(|r| VideoStreamHandle::try_from_raw(r).ok())
        else {
            throw_rtsp(env, BindingErrorKind::RtspMount, "invalid stream handle");
            return;
        };
        let Some(buf) = read_bytes(env, &nal) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_video_to(h, &buf, Pts90khz::new(pts), key_frame)
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushKlvTo(handle, streamHandleRaw, klv, pts, metadataServiceId)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushKlvTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        klv: JByteArray<'local>,
        pts: jlong,
        metadata_service_id: jint,
    ) = () => {
        let Some(h) = u32::try_from(stream_handle_raw)
            .ok()
            .and_then(|r| KlvStreamHandle::try_from_raw(r).ok())
        else {
            throw_rtsp(env, BindingErrorKind::RtspMount, "invalid stream handle");
            return;
        };
        let Ok(service_id) = checked_u8(env, i64::from(metadata_service_id), "metadataServiceId")
        else {
            return;
        };
        let Some(buf) = read_bytes(env, &klv) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_klv_to(h, &buf, Pts90khz::new(pts), service_id)
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushAudioTo(handle, streamHandleRaw, frames, pts)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushAudioTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        frames: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(h) = u32::try_from(stream_handle_raw)
            .ok()
            .and_then(|r| AudioStreamHandle::try_from_raw(r).ok())
        else {
            throw_rtsp(env, BindingErrorKind::RtspMount, "invalid stream handle");
            return;
        };
        let Some(buf) = read_bytes(env, &frames) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_audio_to(h, &buf, Pts90khz::new(pts))
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushSubtitleTo(handle, streamHandleRaw, pts, payload)`.
    fn Java_org_tstrans_rtp_MountHandle_nPushSubtitleTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        pts: jlong,
        payload: JByteArray<'local>,
    ) = () => {
        let Some(h) = u32::try_from(stream_handle_raw)
            .ok()
            .and_then(|r| SubtitleStreamHandle::try_from_raw(r).ok())
        else {
            throw_rtsp(env, BindingErrorKind::RtspMount, "invalid stream handle");
            return;
        };
        let Some(buf) = read_bytes(env, &payload) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_subtitle_to(h, &buf, Pts90khz::new(pts))
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nPushDataTo(handle, streamHandleRaw, data, pts)`. The raw handle
    /// is validated via the strict `u32::try_from` + `DataStreamHandle::try_from_raw`
    /// chain (rejecting negative / out-of-u32 values up front rather than
    /// truncating). A forged handle is a `MOUNT` error (DIFFERS from MuxSender, which
    /// maps forged handles to RtpException(TRANSPORT)).
    fn Java_org_tstrans_rtp_MountHandle_nPushDataTo<'local>(
        env,
        _class,
        handle: jlong,
        stream_handle_raw: jlong,
        data: JByteArray<'local>,
        pts: jlong,
    ) = () => {
        let Some(h) = u32::try_from(stream_handle_raw)
            .ok()
            .and_then(|r| DataStreamHandle::try_from_raw(r).ok())
        else {
            throw_rtsp(env, BindingErrorKind::RtspMount, "invalid stream handle");
            return;
        };
        let Some(buf) = read_bytes(env, &data) else {
            return;
        };
        let Some(res) = with_mount_poisoning(env, handle, |inner| {
            inner.push_data_to(h, &buf, Pts90khz::new(pts))
        }) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

// ── MountHandle: stream-handle accessors (first-of-kind; -1 = none) ──────────

jni_native! {
    /// `MountHandle.nVideoHandle(handle)` — first configured video stream handle, or `-1`.
    fn Java_org_tstrans_rtp_MountHandle_nVideoHandle(env, _class, handle: jlong) -> jlong = 0 => {
        with_mount(env, handle, |inner| {
            inner
                .video_handles()
                .into_iter()
                .next()
                .map(|h| i64::from(h.raw()))
                .unwrap_or(-1)
        })
        .unwrap_or(-1)
    }
}

jni_native! {
    /// `MountHandle.nKlvHandle(handle)` — first configured KLV stream handle, or `-1`.
    fn Java_org_tstrans_rtp_MountHandle_nKlvHandle(env, _class, handle: jlong) -> jlong = 0 => {
        with_mount(env, handle, |inner| {
            inner
                .klv_handles()
                .into_iter()
                .next()
                .map(|h| i64::from(h.raw()))
                .unwrap_or(-1)
        })
        .unwrap_or(-1)
    }
}

jni_native! {
    /// `MountHandle.nAudioHandle(handle)` — first configured audio stream handle, or `-1`.
    fn Java_org_tstrans_rtp_MountHandle_nAudioHandle(env, _class, handle: jlong) -> jlong = 0 => {
        with_mount(env, handle, |inner| {
            inner
                .audio_handles()
                .into_iter()
                .next()
                .map(|h| i64::from(h.raw()))
                .unwrap_or(-1)
        })
        .unwrap_or(-1)
    }
}

jni_native! {
    /// `MountHandle.nSubtitleHandle(handle)` — first configured subtitle stream handle, or `-1`.
    fn Java_org_tstrans_rtp_MountHandle_nSubtitleHandle(
        env,
        _class,
        handle: jlong,
    ) -> jlong = 0 => {
        with_mount(env, handle, |inner| {
            inner
                .subtitle_handles()
                .into_iter()
                .next()
                .map(|h| i64::from(h.raw()))
                .unwrap_or(-1)
        })
        .unwrap_or(-1)
    }
}

jni_native! {
    /// `MountHandle.nDataHandle(handle)` — first configured data stream handle, or `-1`.
    fn Java_org_tstrans_rtp_MountHandle_nDataHandle(env, _class, handle: jlong) -> jlong = 0 => {
        with_mount(env, handle, |inner| {
            inner
                .data_handles()
                .into_iter()
                .next()
                .map(|h| i64::from(h.raw()))
                .unwrap_or(-1)
        })
        .unwrap_or(-1)
    }
}

// ── MountHandle: stream-handle accessors (all-of-kind; long[]) ──────────────

jni_native! {
    /// `MountHandle.nVideoHandles(handle)` → `long[]` of all video stream handles.
    fn Java_org_tstrans_rtp_MountHandle_nVideoHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = with_mount(env, handle, |inner| {
            inner
                .video_handles()
                .into_iter()
                .map(|h| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => return JLongArray::null(),
        };
        let _ = arr.set_region(env, 0, &raws);
        arr
    }
}

jni_native! {
    /// `MountHandle.nKlvHandles(handle)` → `long[]` of all KLV stream handles.
    fn Java_org_tstrans_rtp_MountHandle_nKlvHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = with_mount(env, handle, |inner| {
            inner
                .klv_handles()
                .into_iter()
                .map(|h| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => return JLongArray::null(),
        };
        let _ = arr.set_region(env, 0, &raws);
        arr
    }
}

jni_native! {
    /// `MountHandle.nAudioHandles(handle)` → `long[]` of all audio stream handles.
    fn Java_org_tstrans_rtp_MountHandle_nAudioHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = with_mount(env, handle, |inner| {
            inner
                .audio_handles()
                .into_iter()
                .map(|h| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => return JLongArray::null(),
        };
        let _ = arr.set_region(env, 0, &raws);
        arr
    }
}

jni_native! {
    /// `MountHandle.nSubtitleHandles(handle)` → `long[]` of all subtitle stream handles.
    fn Java_org_tstrans_rtp_MountHandle_nSubtitleHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = with_mount(env, handle, |inner| {
            inner
                .subtitle_handles()
                .into_iter()
                .map(|h| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => return JLongArray::null(),
        };
        let _ = arr.set_region(env, 0, &raws);
        arr
    }
}

jni_native! {
    /// `MountHandle.nDataHandles(handle)` → `long[]` of all data stream handles.
    fn Java_org_tstrans_rtp_MountHandle_nDataHandles<'local>(
        env,
        _class,
        handle: jlong,
    ) -> JLongArray<'local> = JLongArray::null() => {
        let Some(raws) = with_mount(env, handle, |inner| {
            inner
                .data_handles()
                .into_iter()
                .map(|h| i64::from(h.raw()))
                .collect::<Vec<i64>>()
        }) else {
            return JLongArray::null();
        };
        let arr = match env.new_long_array(raws.len()) {
            Ok(a) => a,
            Err(_) => return JLongArray::null(),
        };
        let _ = arr.set_region(env, 0, &raws);
        arr
    }
}

// ── MountHandle: lifecycle ──────────────────────────────────────────────────

jni_native! {
    /// `MountHandle.nFlush(handle)` — drain + broadcast buffered TS;
    /// `RtspException(CLOSED)` once the server ended or the mount was removed.
    fn Java_org_tstrans_rtp_MountHandle_nFlush(env, _class, handle: jlong) = () => {
        let Some(res) = with_mount_poisoning(env, handle, |inner| inner.flush()) else {
            return;
        };
        if let Err(e) = res {
            mount_error_to_jvm(env, e);
        }
    }
}

jni_native! {
    /// `MountHandle.nResetStats(handle)` — zero all flow counters.
    fn Java_org_tstrans_rtp_MountHandle_nResetStats(env, _class, handle: jlong) = () => {
        with_mount_poisoning(env, handle, |inner| inner.reset_stats());
    }
}

jni_native! {
    /// `MountHandle.nClose(handle)` — free the handle-wrapper box (the mount itself
    /// persists in the server until removed or the server ends). No-op on a zero handle.
    fn Java_org_tstrans_rtp_MountHandle_nClose(_env, _class, handle: jlong) = () => {
        // Atomic + idempotent: only the winning close gets the handle wrapper back to
        // drop. No cancel hook — the mount persists in the server until removed or ended.
        let _ = REGISTRY_MOUNT.close(handle as u64);
    }
}

// ---------------------------------------------------------------------------
// Test-only panic-routing probes (feature = "jni-test-hooks"). These force a
// panic through the production `with_mount_poisoning` / `with_server_poisoning`
// helpers — the very helpers the RTSP mutating natives route through — on a real
// leased handle, proving the helper poisons the entry end-to-end so a later real
// op throws. The generic `PanicProbe` proves `with_poisoning` in isolation; these
// exercise it on a real RTSP handle via the production helper. (That each native
// is wired to the helper is a code fact — see the routing above.) Never compiled
// into the shipped JAR.
// ---------------------------------------------------------------------------

jni_native! {
    /// `org.tstrans.internal.PanicProbe.nForcePanicThroughMount(long)` — force a
    /// panic through the production `with_mount_poisoning` helper (the one the
    /// `nPush*`/`nFlush` family routes through) on the leased `MountHandle`. The
    /// outer `jni_catch` surfaces the panic as a `RuntimeException`; the entry is
    /// poisoned, so a subsequent real mount op leases `None` → `IllegalStateException`.
    #[cfg(feature = "jni-test-hooks")]
    fn Java_org_tstrans_internal_PanicProbe_nForcePanicThroughMount(
        env,
        _class,
        handle: jlong,
    ) = () => {
        with_mount_poisoning(env, handle, |_inner| {
            panic!("probe: torn mount mutation (jni-test-hooks)");
        });
    }
}

jni_native! {
    /// `org.tstrans.internal.PanicProbe.nForcePanicThroughServer(long)` — force a
    /// panic through the production `with_server_poisoning` helper (the one
    /// `nStop`/`nAdd*Mount` route through) on the leased `RtspServer`. Poisons the
    /// server entry; a later real server op then throws `IllegalStateException`.
    #[cfg(feature = "jni-test-hooks")]
    fn Java_org_tstrans_internal_PanicProbe_nForcePanicThroughServer(
        env,
        _class,
        handle: jlong,
    ) = () => {
        with_server_poisoning(env, handle, |_server| {
            panic!("probe: torn server mutation (jni-test-hooks)");
        });
    }
}
