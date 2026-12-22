//! `tst_rtsp_client_builder_*` C entry points.
//!
//! Wraps `tst_rtp::RtspClientBuilder` with a mutable opaque handle so C
//! callers can configure a client incrementally before calling
//! `tst_rtsp_client_builder_connect`.
//!
//! # Builder pattern divergence from the Rust API
//!
//! `RtspClientBuilder` uses consuming `mut self -> Self` chain methods.
//! To support mutable-in-place C setter semantics we store the configuration
//! fields directly in `TstRtspClientBuilder` (see `bindings/c/core/src/handle.rs`)
//! and reconstruct the Rust builder from them at `connect` time. This avoids
//! the `mem::replace(inner, RtspClientBuilder::new(...))` dance which would
//! require passing a dummy URL and re-parsing it on every setter.
//!
//! # Transport preference
//!
//! `RtspTransportPref` is encoded in the URL query string
//! (`?transport=tcp|udp`) for callers using `RtspClient::connect` directly.
//! The C ABI exposes it as an integer enum so callers do not need to
//! manipulate URL strings themselves.  The pref is stored in
//! `TstRtspClientBuilder.transport_pref` and applied at connect time with
//! `RtspClientBuilder::transport_preference`, overriding the URL's query.
//!
//! # Auth scheme
//!
//! `RtspClientBuilder::auth(username, password)` provides credentials that
//! the client sends in response to the server's `WWW-Authenticate` challenge.
//! The actual auth *scheme* (Basic vs Digest MD5 vs Digest SHA-256) is always
//! negotiated by the server — the three C auth entry points are named for
//! discoverability and documentation purposes.  Internally all three store the
//! same username + password; the builder does not pre-select a scheme.
//!
//! # TLS root certificates
//!
//! `RtspClientBuilder::tls_root_certs` takes a `rustls::RootCertStore`.
//! The C ABI stores the raw PEM bytes and parses them into a `RootCertStore`
//! at connect time in a build with the `tls` feature (`TST_HAS_TLS`).
//! Without it, calling `tst_rtsp_client_builder_tls_root_cert_pem` still
//! succeeds (it stores the bytes) but `_connect` will surface an error if the
//! URL uses `rtsps://`.

use std::os::raw::c_char;
use std::ptr;

use tst_rtp::RtspMediaSource;
use tst_rtp::url::RtspTransportPref;

use crate::error::{TstError, record_bad_enum, set_last_error};
use crate::handle::TstRtspClientBuilder;
use crate::panic::ffi_catch;

// ---------------------------------------------------------------------------
// Constructor
// ---------------------------------------------------------------------------

/// Allocate a new RTSP client builder targeting `url`.
///
/// `url` must be a NUL-terminated `rtsp://` or `rtsps://` URL string.
/// Transport preference, auth credentials, keepalive policy, and (for
/// `rtsps://`) TLS root certificates may be set with the `_transport_pref`,
/// `_auth_*`, `_keepalive`, and `_tls_root_cert_pem` setters before calling
/// `tst_rtsp_client_builder_connect` to open a live session.
///
/// `?recv_timeout=<ms>` on `url` configures a persistent receive deadline
/// on the transport `tst_rtsp_session_into_demux_receiver` returns —
/// expiry surfaces through `tst_rtp_demux_receiver_next_event` as
/// `TST_E_BUFFER_FULL` (-4), retryable. Client-local — never rendered
/// onto the RTSP request line.
///
/// Returns a non-NULL builder pointer on success, or NULL with the
/// thread-local last-error populated on failure (a bad URL, or a panic
/// caught inside the call; an allocation failure aborts the process).
/// The caller must eventually pass the pointer to
/// `tst_rtsp_client_builder_connect` (which consumes it) or
/// `tst_rtsp_client_builder_free` (which discards it).
///
/// A builder is a single-thread object; see "Threading and lifetime" in the
/// header preamble.
///
/// # Safety
///
/// `url` must be a valid, NUL-terminated C string that lives for the
/// duration of this call.  The returned pointer is owned by the caller
/// and must not be aliased.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_new(
    url: *const c_char,
) -> *mut TstRtspClientBuilder {
    ffi_catch(ptr::null_mut(), || {
        let Some(url_str) =
            (unsafe { crate::c_str::c_str_arg(url, TstError::InvalidConfig, "url") })
        else {
            return ptr::null_mut();
        };
        match TstRtspClientBuilder::from_url(url_str) {
            Ok(b) => TstRtspClientBuilder::into_raw(Box::new(b)),
            Err(e) => {
                set_last_error(TstError::RtspProtocol, &format!("URL parse error: {e}"));
                ptr::null_mut()
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Setters
// ---------------------------------------------------------------------------

/// Set the RTSP transport preference.
///
/// `pref` values:
/// - `0` — UDP first; fall back to TCP-interleaved on 461
/// - `1` — force UDP; surface an error on 461 instead of falling back
/// - `2` — force TCP-interleaved; skip the UDP attempt entirely
///
/// Calling this overrides the URL's own default, `0` included. Not calling
/// it leaves the URL in charge: its `?transport=` key if it has one, else
/// UDP first with TCP fallback on 461 for `rtsp://` and TCP-interleaved
/// only for `rtsps://`, so the media never leaves the TLS connection. On an
/// `rtsps://` URL `0` and `1` ask for UDP, and a server that grants it sends
/// the media unencrypted.
///
/// Must be called before `tst_rtsp_client_builder_connect`.
/// No-op (with last-error set to `TST_E_INVALID_CONFIG`) if `pref` is
/// out of range or `builder` is NULL.
///
/// # Safety
///
/// `builder` must be a non-NULL pointer returned by
/// `tst_rtsp_client_builder_new` and not yet freed or consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_transport_pref(
    builder: *mut TstRtspClientBuilder,
    pref: u32,
) {
    ffi_catch((), || {
        let b = match unsafe { builder.as_mut() } {
            Some(b) => b,
            None => {
                set_last_error(TstError::InvalidConfig, "builder is null");
                return;
            }
        };
        let pref_enum = match pref {
            0 => RtspTransportPref::PreferUdp,
            1 => RtspTransportPref::ForceUdp,
            2 => RtspTransportPref::ForceTcp,
            other => {
                set_last_error(
                    TstError::InvalidConfig,
                    &format!(
                        "invalid transport_pref {other}; expected 0 (PreferUdp), 1 (ForceUdp), or 2 (ForceTcp)"
                    ),
                );
                return;
            }
        };
        b.transport_pref = Some(pref_enum);
    });
}

/// The senders an RTSP session over UDP takes its media from
/// (`tst_rtsp_client_builder_media_source`). Mirrors `tst_rtp::RtspMediaSource`.
#[repr(C)]
#[derive(Clone, Copy)]
pub enum TstRtspMediaSource {
    /// The RTSP server's own address and the address the SETUP reply names
    /// in `source=`. The default.
    SetupReply = 0,
    /// Only the address the setter names.
    Ip = 1,
    /// Every sender.
    Any = 2,
}

impl TstRtspMediaSource {
    /// Validate a raw C `int32_t` against the known discriminants (same
    /// shape as `TstVideoCodec::from_c_int`).
    pub(crate) fn from_c_int(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::SetupReply),
            1 => Some(Self::Ip),
            2 => Some(Self::Any),
            _ => None,
        }
    }
}

/// Choose the senders an RTSP session over UDP takes its media from (Provisional).
///
/// `kind` is one of the `TST_RTSP_MEDIA_SOURCE_*` values:
/// - `TST_RTSP_MEDIA_SOURCE_SETUP_REPLY` (the default): the RTSP server's
///   own address and the address the SETUP reply names in `source=`, both
///   the server's as far as the client can know (a server behind NAT may
///   name its private address); an IPv6 address may be in brackets, and a
///   `:port` after the address is not read. A `source=` that names no
///   sender (an unspecified, multicast or broadcast address, or one of the
///   other address family than the control connection) is ignored. A host
///   name there is resolved once, at SETUP:
///   one that gives no address of the control connection's family by the
///   request's deadline is ignored, with no error (the C library has no
///   view of the Rust library's log), and the server's own address is
///   taken; `TST_RTSP_MEDIA_SOURCE_ANY` or `_IP` takes the media from other
///   addresses.
/// - `TST_RTSP_MEDIA_SOURCE_IP`: only `ip`, a NUL-terminated IPv4 or IPv6
///   address literal (`"192.0.2.7"`, `"2001:db8::7"`), whatever the reply
///   says; one no datagram can come from (an unspecified, multicast or
///   broadcast address) is refused.
/// - `TST_RTSP_MEDIA_SOURCE_ANY`: every sender, as before this setter
///   existed: the way back for a server whose media leaves an address it
///   does not name.
///
/// `ip` is read only for `TST_RTSP_MEDIA_SOURCE_IP`. A sender's address is
/// compared, never its port, and UDP does not authenticate it: a packet that
/// claims the taken address is accepted. Media from another address is
/// dropped and counted (`tst_rtp_demux_receiver_get_source_rejected` on the
/// receiver the session becomes); unless `TST_RTSP_MEDIA_SOURCE_ANY`, that
/// receiver takes nothing before the client's first PLAY. A session over
/// TCP-interleaved is not affected.
///
/// Must be called before `tst_rtsp_client_builder_connect`. Returns 0, or
/// `TST_E_INVALID_CONFIG` with the builder unchanged when `builder` is NULL,
/// `kind` is not a `TST_RTSP_MEDIA_SOURCE_*` value, or `kind` is `_IP` and
/// `ip` is NULL, not an address literal, or an address no datagram can come
/// from.
///
/// # Safety
///
/// `builder` must be NULL or a pointer returned by
/// `tst_rtsp_client_builder_new` and not yet freed or consumed. `ip` must be
/// NULL or a NUL-terminated C string that lives for the duration of this
/// call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_media_source(
    builder: *mut TstRtspClientBuilder,
    kind: i32,
    ip: *const c_char,
) -> libc::c_int {
    ffi_catch(TstError::Internal as i32, || {
        let Some(b) = (unsafe { builder.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "builder is null");
            return TstError::InvalidConfig as i32;
        };
        let Some(kind) = TstRtspMediaSource::from_c_int(kind) else {
            record_bad_enum("kind", kind, "TST_RTSP_MEDIA_SOURCE_*");
            return TstError::InvalidConfig as i32;
        };
        let source = match kind {
            TstRtspMediaSource::SetupReply => RtspMediaSource::SetupReply,
            TstRtspMediaSource::Any => RtspMediaSource::Any,
            TstRtspMediaSource::Ip => {
                let Some(text) =
                    (unsafe { crate::c_str::c_str_arg(ip, TstError::InvalidConfig, "ip") })
                else {
                    return TstError::InvalidConfig as i32;
                };
                match text.parse() {
                    Ok(addr) => RtspMediaSource::Ip(addr),
                    Err(_) => {
                        set_last_error(
                            TstError::InvalidConfig,
                            &format!("ip {text:?} is not an IPv4 or IPv6 address literal"),
                        );
                        return TstError::InvalidConfig as i32;
                    }
                }
            }
        };
        if !source.is_usable() {
            set_last_error(
                TstError::InvalidConfig,
                "ip is an address no datagram can come from (unspecified, multicast or broadcast)",
            );
            return TstError::InvalidConfig as i32;
        }
        b.media_source = source;
        0
    })
}

/// Set the local ports an RTSP session over UDP binds its media sockets in:
/// RTP on an even port `p >= lo` and RTCP on `p + 1 <= hi`, tried from a
/// random even port of the range, at most 32 times. For a firewall that
/// passes media to this host only on known ports
/// (`tst_rtsp_client_builder_udp_port_range(b, 5004, 5019)` gives the ports
/// this client used before the setter existed). Not called, an even pair the
/// operating system picks.
///
/// When no pair of the range is free at SETUP, the default transport
/// preference sets up over TCP-interleaved instead; a forced UDP preference
/// fails `tst_rtsp_client_builder_connect` with `TST_E_RTSP_IO`.
///
/// Must be called before `tst_rtsp_client_builder_connect`. Returns 0, or
/// `TST_E_INVALID_CONFIG` with the builder unchanged when `builder` is NULL or
/// the range holds no such pair (`lo` of 0, `lo` above `hi`, or no even port
/// with its next one inside).
///
/// # Safety
///
/// `builder` must be NULL or a pointer returned by
/// `tst_rtsp_client_builder_new` and not yet freed or consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_udp_port_range(
    builder: *mut TstRtspClientBuilder,
    lo: u16,
    hi: u16,
) -> libc::c_int {
    ffi_catch(TstError::Internal as i32, || {
        let Some(b) = (unsafe { builder.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "builder is null");
            return TstError::InvalidConfig as i32;
        };
        // The rule the client's connect refuses a range by.
        let first = u32::from(lo) + u32::from(lo % 2);
        if lo == 0 || first >= u32::from(hi) {
            set_last_error(
                TstError::InvalidConfig,
                &format!("udp port range {lo}-{hi} holds no even port p >= 1 with p + 1 <= {hi}"),
            );
            return TstError::InvalidConfig as i32;
        }
        b.udp_port_range = Some((lo, hi));
        0
    })
}

/// Set the addresses to dial, and only these, in place of resolving the
/// URL's host (Provisional). For a service that dials addresses its users name: it
/// resolves the host, checks every address and gives the checked ones here,
/// so the address checked is the address dialled.
///
/// `addrs` is an array of `n` NUL-terminated IPv4 or IPv6 address literals
/// (`"192.0.2.7"`, `"2001:db8::7"`; no port, brackets or `%scope`), copied by
/// this call. They are dialled in this order at the URL's port, an
/// IPv4-mapped IPv6 address over IPv4, and share the one connect timeout. The
/// URL's host stays the name in the request URI and, for `rtsps://`, the TLS
/// server name and the name the certificate is checked against.
///
/// A client given addresses resolves no host name a SETUP reply's `source=`
/// gives, and a reply that moves the media to a multicast group fails the
/// setup with `TST_E_RTSP_UNSUPPORTED`: the server would otherwise
/// pick what this host looks up or joins. A redirect is not followed; a
/// caller that follows one checks the new host's addresses and gives them to
/// a new builder.
///
/// Must be called before `tst_rtsp_client_builder_connect`; a second call
/// replaces the list. Returns 0, or `TST_E_INVALID_CONFIG` with the builder
/// unchanged when `builder` or `addrs` is NULL, `n` is 0, or an entry is
/// NULL, not an address literal, or an address that names no single host (an
/// unspecified, multicast or broadcast address).
///
/// # Safety
///
/// `builder` must be NULL or a pointer returned by
/// `tst_rtsp_client_builder_new` and not yet freed or consumed. `addrs` must
/// be NULL or point to `n` pointers, each NULL or a NUL-terminated C string,
/// that live for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_connect_to(
    builder: *mut TstRtspClientBuilder,
    addrs: *const *const c_char,
    n: usize,
) -> libc::c_int {
    ffi_catch(TstError::Internal as i32, || {
        let refuse = |text: &str| {
            set_last_error(TstError::InvalidConfig, text);
            TstError::InvalidConfig as i32
        };
        let Some(b) = (unsafe { builder.as_mut() }) else {
            return refuse("builder is null");
        };
        if addrs.is_null() {
            return refuse("addrs is null");
        }
        let mut ips = Vec::new();
        for i in 0..n {
            let name = format!("addrs[{i}]");
            let Some(text) =
                (unsafe { crate::c_str::c_str_arg(*addrs.add(i), TstError::InvalidConfig, &name) })
            else {
                return TstError::InvalidConfig as i32;
            };
            match text.parse() {
                Ok(ip) => ips.push(ip),
                Err(_) => {
                    return refuse(&format!(
                        "{name} {text:?} is not an IPv4 or IPv6 address literal"
                    ));
                }
            }
        }
        // The port is the URL's; only the list is checked here.
        if let Err(text) = tst_core::net::dial::checked_dial_addrs(&ips, 0) {
            return refuse(&format!("addrs: {text}"));
        }
        b.connect_to = Some(ips);
        0
    })
}

/// Enable or disable the automatic keepalive pings.
///
/// When `enabled` is `true` (the default), the builder's connect call
/// starts periodic OPTIONS requests at `session_timeout / 2`, sent by the
/// client's own thread, to prevent the server from expiring the
/// session.  Pass `false` to suppress the pings — useful
/// for short-lived sessions or when the caller manages keepalives
/// manually.
///
/// Must be called before `tst_rtsp_client_builder_connect`.
///
/// # Safety
///
/// `builder` must be a non-NULL pointer returned by
/// `tst_rtsp_client_builder_new` and not yet freed or consumed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_keepalive(
    builder: *mut TstRtspClientBuilder,
    enabled: bool,
) {
    ffi_catch((), || match unsafe { builder.as_mut() } {
        Some(b) => b.auto_keepalive = enabled,
        None => set_last_error(TstError::InvalidConfig, "builder is null"),
    });
}

/// Supply a PEM-encoded CA certificate bundle for `rtsps://` connections.
///
/// `cert_pem` must point to `cert_len` bytes of PEM-encoded certificate
/// data (one or more X.509 certificates in `-----BEGIN CERTIFICATE-----`
/// / `-----END CERTIFICATE-----` blocks).  The bytes are copied into the
/// builder; the caller's buffer does not need to outlive this call.
///
/// When the builder connects to an `rtsps://` URL, the PEM bytes are
/// parsed into a root certificate store and used to validate the server's
/// TLS certificate chain.  If this setter is not called, the system native
/// trust store is used as the default.
///
/// No-op (with last-error set) if `builder` or `cert_pem` is NULL, or if
/// `cert_len` is zero.
///
/// Works in a build with the `tls` feature (`TST_HAS_TLS`). The setter stores
/// the raw PEM bytes either way; without the feature they are never used, and
/// `tst_rtsp_client_builder_connect` with an `rtsps://` URL fails with
/// `TST_E_RTSP_TLS`.
///
/// # Safety
///
/// - `builder` must be non-NULL and returned by `tst_rtsp_client_builder_new`.
/// - `cert_pem` must point to at least `cert_len` valid bytes.
/// - Neither pointer needs to outlive this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_tls_root_cert_pem(
    builder: *mut TstRtspClientBuilder,
    cert_pem: *const u8,
    cert_len: usize,
) {
    ffi_catch((), || {
        let b = match unsafe { builder.as_mut() } {
            Some(b) => b,
            None => {
                set_last_error(TstError::InvalidConfig, "builder is null");
                return;
            }
        };
        if cert_pem.is_null() || cert_len == 0 {
            set_last_error(TstError::InvalidConfig, "cert_pem is null or cert_len is 0");
            return;
        }
        let bytes = match unsafe { crate::ffi_slice::ffi_slice(cert_pem, cert_len, "cert_pem") } {
            Ok(s) => s,
            Err(_) => return,
        };
        b.tls_root_cert_pem = Some(bytes.to_vec());
    });
}

/// Free a builder without connecting.
///
/// Use this on error paths where the builder was partially configured and
/// you want to discard it.  After this call the pointer is invalid; any
/// further use is undefined behavior.  NULL is a no-op.
///
/// Prefer `tst_rtsp_client_builder_connect` which also consumes the builder —
/// `_free` is the error-path companion.
///
/// # Safety
///
/// `builder` must be NULL, or a pointer returned by
/// `tst_rtsp_client_builder_new` that has not yet been freed or passed to
/// `_connect`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_rtsp_client_builder_free(builder: *mut TstRtspClientBuilder) {
    ffi_catch((), || {
        if builder.is_null() {
            return;
        }
        // SAFETY: caller guarantees valid, unaliased, un-freed pointer.
        let _ = unsafe { TstRtspClientBuilder::from_raw(builder) };
        // Box drops at end of scope.
    });
}
