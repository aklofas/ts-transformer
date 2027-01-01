//! `TstHlsPublisherBuilder` — opaque builder for the HLS publisher.
//!
//! `tst_hls::HlsPublisherBuilder` setters take `&mut self`, which maps
//! straight onto in-place C mutation. The opaque builder here wraps it in
//! an `Option` so `_build` can take it out: a null inner (only reachable
//! after a double-build) makes setters no-ops and `_build` fail with
//! HlsConfig.
//!
//! Build with the chain:
//!
//! ```c
//! TstHlsPublisherBuilder *b = tst_hls_publisher_builder_new();
//! tst_hls_publisher_builder_bind(b, "127.0.0.1:8080");
//! tst_hls_publisher_builder_output_dir(b, "/tmp/hls");
//! tst_hls_publisher_builder_segment_duration_ms(b, 2000);
//! TstPublisher *pub = tst_hls_publisher_builder_build(b); // consumes b
//! ```

use std::net::SocketAddr;
use std::os::raw::c_char;
use std::time::Duration;

use tst_core::url::redact_url;
use tst_hls::{HlsMode, HlsPublisherBuilder, HttpLimits};

use crate::error::{TstError, set_last_error};
use crate::hls::publisher::{PublisherImpl, TstPublisher};

// ---------------------------------------------------------------------------
// Handle type
// ---------------------------------------------------------------------------

/// Opaque accumulator for HLS publisher configuration.
///
/// Allocated by [`tst_hls_publisher_builder_new`], mutated by the
/// `_builder_*` setters, and consumed by
/// [`tst_hls_publisher_builder_build`] (or freed by
/// [`tst_hls_publisher_builder_free`]).
pub struct TstHlsPublisherBuilder {
    /// `Option` so `build` can take it out.
    /// `None` only after `build` consumes it.
    inner: Option<HlsPublisherBuilder>,
}

/// Apply a setter to the inner builder in place. No-op (records
/// nothing) if the inner has already been consumed.
fn map_inner(b: &mut TstHlsPublisherBuilder, f: impl FnOnce(&mut HlsPublisherBuilder)) {
    if let Some(inner) = b.inner.as_mut() {
        f(inner);
    }
}

// ---------------------------------------------------------------------------
// new / free
// ---------------------------------------------------------------------------

/// Create a new HLS publisher builder seeded with library defaults
/// (LIVE mode, 4 s segments, bind `127.0.0.1:8080`, output dir
/// `<system-temp>/tstrans-hls`). Returns `NULL` only when a panic is caught
/// inside the call (last-error `TST_E_PANIC_CAUGHT`); an allocation failure
/// aborts the process.
///
/// A builder is a single-thread object; see "Threading and lifetime" in the
/// header preamble.
///
/// # Safety
///
/// Sound under any caller invocation. The returned builder must eventually
/// be consumed by `tst_hls_publisher_builder_build` or released with
/// `tst_hls_publisher_builder_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_new() -> *mut TstHlsPublisherBuilder {
    crate::panic::ffi_catch(std::ptr::null_mut(), || {
        Box::into_raw(Box::new(TstHlsPublisherBuilder {
            inner: Some(HlsPublisherBuilder::new()),
        }))
    })
}

/// Free an HLS publisher builder previously returned by
/// `tst_hls_publisher_builder_new`.
///
/// Safe to call with `NULL` (no-op). Not needed after a successful
/// `tst_hls_publisher_builder_build` — that call consumes the builder.
///
/// # Safety
///
/// `b` must be NULL or a valid non-freed `*mut TstHlsPublisherBuilder`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_free(b: *mut TstHlsPublisherBuilder) {
    crate::panic::ffi_catch((), || {
        if !b.is_null() {
            drop(unsafe { Box::from_raw(b) });
        }
    });
}

// ---------------------------------------------------------------------------
// Setters
// ---------------------------------------------------------------------------

/// Set the HTTP server bind address (e.g., `"127.0.0.1:8080"`,
/// `"0.0.0.0:0"` for an ephemeral port, or an IPv6 literal in brackets).
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` if `bind_addr` is not a parseable socket address.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `bind_addr` must be a
/// NUL-terminated C string valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_bind(
    b: *mut TstHlsPublisherBuilder,
    bind_addr: *const c_char,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let Some(s) =
            (unsafe { crate::c_str::parse_c_str(bind_addr, TstError::HlsConfig, "bind_addr") })
        else {
            return TstError::HlsConfig as i32;
        };
        let addr: SocketAddr = match s.parse() {
            Ok(a) => a,
            Err(e) => {
                set_last_error(
                    TstError::HlsConfig,
                    &format!("bind_addr '{}' is not a socket address: {e}", redact_url(s)),
                );
                return TstError::HlsConfig as i32;
            }
        };
        map_inner(builder, |inner| {
            inner.bind(addr);
        });
        0
    })
}

/// Set the filesystem directory for `.ts` segments + `playlist.m3u8`.
///
/// Give each publisher its own: building one first deletes every
/// `segment_*.ts` and the `playlist.m3u8` already in the directory, also
/// when the build then fails to bind.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` if `path` is null / not valid UTF-8.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `path` must be a NUL-terminated
/// C string valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_output_dir(
    b: *mut TstHlsPublisherBuilder,
    path: *const c_char,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let Some(s) =
            (unsafe { crate::c_str::parse_c_str(path, TstError::HlsConfig, "output_dir") })
        else {
            return TstError::HlsConfig as i32;
        };
        let owned = s.to_string();
        map_inner(builder, |inner| {
            inner.output_dir(owned);
        });
        0
    })
}

/// Set the segment duration in milliseconds: the target length of a segment
/// (the playlist advertises `ceil` of it as `#EXT-X-TARGETDURATION`).
/// Through the mux publisher, a keyframe begins a new segment once the open
/// one has reached it; without one in time another frame does, before the
/// segment is 499 ms longer than it. A duration below 500 ms makes the build
/// fail with `TST_E_HLS_CONFIG`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_segment_duration_ms(
    b: *mut TstHlsPublisherBuilder,
    ms: u32,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        map_inner(builder, |inner| {
            inner.segment_duration(Duration::from_millis(ms as u64));
        });
        0
    })
}

/// Set the wall-clock age (in milliseconds) at which a segment of a raw
/// relay whose caller cuts by itself (`tst_publisher_cut_segment`) is cut
/// without it, counted by `tst_hls_publisher_get_forced_cuts`. Not used by
/// a mux publisher, nor before the relay's first explicit cut; no call
/// reports a value left unused that way.
///
/// A non-zero `ms` must be at least the segment duration; a smaller
/// value is rejected later at `tst_hls_publisher_builder_build` with
/// `TST_E_HLS_CONFIG`.
///
/// Passing `ms == 0` is a no-op that leaves the library default in effect
/// (`2 × segment_duration`). A fresh builder already carries this default,
/// so `0` is only meaningful as "do not override the cap"; the underlying
/// `tst-hls` builder exposes no reset-to-default setter, so a `0` after a
/// prior non-zero call does **not** clear the earlier value. Callers that
/// need the default should simply never call this setter.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_max_segment_duration_ms(
    b: *mut TstHlsPublisherBuilder,
    ms: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        // 0 => leave the library default (None) in place: a fresh builder is
        // already seeded with the default, so applying nothing is correct.
        if ms != 0 {
            map_inner(builder, |inner| {
                inner.max_segment_duration(Duration::from_millis(ms));
            });
        }
        0
    })
}

/// Set the rolling playlist window size (segment count) used in LIVE mode.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_playlist_window(
    b: *mut TstHlsPublisherBuilder,
    n: u32,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        map_inner(builder, |inner| {
            inner.playlist_window(n as usize);
        });
        0
    })
}

/// Set the playlist mode: `0` = LIVE, `1` = EVENT, `2` = VOD.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` for an out-of-range `mode` (the builder is left
/// unchanged in that case).
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_mode(
    b: *mut TstHlsPublisherBuilder,
    mode: u32,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let hls_mode = match mode {
            0 => HlsMode::Live,
            1 => HlsMode::Event,
            2 => HlsMode::Vod,
            other => {
                set_last_error(
                    TstError::HlsConfig,
                    &format!("invalid hls mode {other} (expected 0=LIVE, 1=EVENT, 2=VOD)"),
                );
                return TstError::HlsConfig as i32;
            }
        };
        map_inner(builder, |inner| {
            inner.mode(hls_mode);
        });
        0
    })
}

/// Enable HTTP Basic auth on the playlist + segment endpoints.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` if `user` / `pass` is null / not valid UTF-8.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `user` and `pass` must be
/// NUL-terminated C strings valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_basic_auth(
    b: *mut TstHlsPublisherBuilder,
    user: *const c_char,
    pass: *const c_char,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let Some(u) = (unsafe { crate::c_str::parse_c_str(user, TstError::HlsConfig, "user") })
        else {
            return TstError::HlsConfig as i32;
        };
        let Some(p) = (unsafe { crate::c_str::parse_c_str(pass, TstError::HlsConfig, "pass") })
        else {
            return TstError::HlsConfig as i32;
        };
        let (u, p) = (u.to_string(), p.to_string());
        map_inner(builder, |inner| {
            inner.basic_auth(u, p);
        });
        0
    })
}

/// Let pages of another web origin read the playlist and the segments
/// (CORS): `origin` is `*`, or one origin such as `https://ui.example` with
/// no path and no trailing slash, written as the browser sends it. Not
/// called, the server sends no CORS header.
///
/// With it every response to a request that parses carries
/// `Access-Control-Allow-Origin` (the `400` and `431` to one that does not
/// carry none), and a browser's preflight is answered before
/// authentication; every other request still needs the credentials of
/// `tst_hls_publisher_builder_basic_auth`. Text that is no origin makes
/// `tst_hls_publisher_builder_build` fail with `TST_E_HLS_CONFIG`, unless the
/// built-in server is switched off: it is ignored then.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` if `origin` is null / not valid UTF-8.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `origin` must be a
/// NUL-terminated C string valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_cors_origin(
    b: *mut TstHlsPublisherBuilder,
    origin: *const c_char,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let Some(o) = (unsafe { crate::c_str::parse_c_str(origin, TstError::HlsConfig, "origin") })
        else {
            return TstError::HlsConfig as i32;
        };
        let o = o.to_string();
        map_inner(builder, |inner| {
            inner.cors_origin(o);
        });
        0
    })
}

/// Enable HTTPS by supplying PEM cert + key paths.
///
/// Works in a build with the `tls` feature (`TST_HAS_TLS`). Without it,
/// `tst_hls_publisher_builder_build` rejects a TLS-configured builder with
/// `TST_E_HLS_TLS`.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` if either path is null / not valid UTF-8.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `cert_path` and `key_path` must
/// be NUL-terminated C strings valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_enable_tls(
    b: *mut TstHlsPublisherBuilder,
    cert_path: *const c_char,
    key_path: *const c_char,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let Some(cert) =
            (unsafe { crate::c_str::parse_c_str(cert_path, TstError::HlsConfig, "cert_path") })
        else {
            return TstError::HlsConfig as i32;
        };
        let Some(key) =
            (unsafe { crate::c_str::parse_c_str(key_path, TstError::HlsConfig, "key_path") })
        else {
            return TstError::HlsConfig as i32;
        };
        let (cert, key) = (cert.to_string(), key.to_string());
        map_inner(builder, |inner| {
            inner.enable_tls(cert, key);
        });
        0
    })
}

/// Change one HTTP limit on the builder, keeping the others in effect (the
/// defaults, with what `from_url` or an earlier setter set).
fn change_limit(b: &mut TstHlsPublisherBuilder, change: impl FnOnce(HttpLimits) -> HttpLimits) {
    map_inner(b, |inner| {
        let limits = change(inner.config().http_limits);
        inner.http_limits(limits);
    });
}

/// Set how many connections the built-in HTTP server serves at once, one
/// it has ended and that still holds its place included (default 256). At
/// the cap a newcomer takes the place of an idle connection, which is
/// closed: of the client sources (an IPv4 address or an IPv6 /64) with an
/// idle connection, the oldest of the one that holds the most places.
/// Failing that it takes the place of a connection whose client has taken
/// nothing for 3 s (or half the write timeout, when shorter) while the
/// server has bytes for it, which is reset: of the sources with one, the
/// newcomer's own left out, the connection stalled longest of the one that
/// holds the most places. With neither, the newcomer is closed at once, with
/// nothing sent. Behind one NAT or proxy, or on a loopback bind, every client
/// is one source and no newcomer takes a stalled place. The other limits keep
/// their values; a later `tst_hls_publisher_builder_from_url` replaces them
/// all.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null. A `0` is
/// refused by `tst_hls_publisher_builder_build` with `TST_E_HLS_CONFIG`.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_max_connections(
    b: *mut TstHlsPublisherBuilder,
    n: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| l.with_max_connections(n));
        0
    })
}

/// Set how long the TLS handshake may take, and then each request head,
/// each on its own, in milliseconds (default 10 000). It also ends a
/// keep-alive connection that sends no next request within it. The other
/// limits keep their values.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null. A `0` is
/// refused by `tst_hls_publisher_builder_build` with `TST_E_HLS_CONFIG`.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_request_timeout_ms(
    b: *mut TstHlsPublisherBuilder,
    ms: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| {
            l.with_request_timeout(Duration::from_millis(ms))
        });
        0
    })
}

/// Set how long a write may make no progress before the connection is
/// reset, in milliseconds (default 30 000). The other limits keep their
/// values.
///
/// A client that reads slowly can take nothing for a second or more at a
/// time, since its kernel may announce new room only in large steps: a value
/// of a second or two can reset a client that is reading. The default is far
/// above that.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null. A `0` is
/// refused by `tst_hls_publisher_builder_build` with `TST_E_HLS_CONFIG`.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_write_timeout_ms(
    b: *mut TstHlsPublisherBuilder,
    ms: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| l.with_write_timeout(Duration::from_millis(ms)));
        0
    })
}

/// Set the slowest a client may take a response, in bytes a second
/// (default 32 768); `0` turns the rule off. A client that takes less over
/// a write timeout is reset, while a response is sent (at the defaults on
/// Linux one of less than about 0.9 MB is not judged then) and, where the
/// server can count what the kernel holds, after the server has ended the connection.
/// The other limits keep their values.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_min_send_rate(
    b: *mut TstHlsPublisherBuilder,
    bytes_per_second: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| l.with_min_send_rate(bytes_per_second));
        0
    })
}

/// Set each connection's send buffer in the kernel, in bytes (default
/// 262 144); `0` leaves it to the kernel's own sizing, and the server takes
/// a value from 1 to 4 095 as 4 096. The other limits keep their values.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null. A value
/// over the server's most is refused by `tst_hls_publisher_builder_build`
/// with `TST_E_HLS_CONFIG`.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_send_buffer(
    b: *mut TstHlsPublisherBuilder,
    bytes: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| l.with_send_buffer(bytes));
        0
    })
}

/// Set the largest request head, start line included, in bytes (default
/// 16 384, at most 65 536). A larger one is answered 431 and the
/// connection closed. The other limits keep their values.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null. A `0` or a
/// value over 65 536 is refused by `tst_hls_publisher_builder_build` with
/// `TST_E_HLS_CONFIG`.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_max_header_bytes(
    b: *mut TstHlsPublisherBuilder,
    bytes: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| l.with_max_header_bytes(bytes));
        0
    })
}

/// Set the most header lines in one request (default 64, at most 1 024).
/// More are answered 431 and the connection closed. The other limits keep
/// their values.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null. A `0` or a
/// value over 1 024 is refused by `tst_hls_publisher_builder_build` with
/// `TST_E_HLS_CONFIG`.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_max_headers(
    b: *mut TstHlsPublisherBuilder,
    n: u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        change_limit(builder, |l| l.with_max_headers(n));
        0
    })
}

/// Files-only mode: write segments and the playlist, start no HTTP server.
/// The bind address, credentials, CORS origin, HTTP limits and TLS paths are
/// then ignored (no TLS path is checked or loaded, and a credential pair a URL
/// would have refused is not checked either), the publisher has no local
/// address, and `tst_hls_publisher_get_server_stats` answers
/// `TST_E_HLS_CONFIG`. A later `tst_hls_publisher_builder_from_url` replaces
/// it with the URL's server, as it replaces every setting.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_no_server(
    b: *mut TstHlsPublisherBuilder,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        map_inner(builder, |inner| {
            inner.no_server();
        });
        0
    })
}

/// Read one HTTP limit in effect on the builder into `*out`.
///
/// # Safety
///
/// `b` is null or a valid non-freed builder; `out` is null or writable.
unsafe fn read_limit(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
    read: impl FnOnce(&HttpLimits) -> u64,
) -> libc::c_int {
    let Some(builder) = (unsafe { b.as_ref() }) else {
        set_last_error(TstError::InvalidConfig, "null hls builder pointer");
        return TstError::InvalidConfig as i32;
    };
    if out.is_null() {
        set_last_error(TstError::InvalidConfig, "null out pointer");
        return TstError::InvalidConfig as i32;
    }
    let Some(inner) = builder.inner.as_ref() else {
        set_last_error(TstError::HlsConfig, "hls builder already consumed");
        return TstError::HlsConfig as i32;
    };
    unsafe { *out = read(&inner.config().http_limits) };
    0
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Read the connections served at once in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_max_connections`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_max_connections(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| l.max_connections)
    })
}

/// Read the TLS handshake's and each request head's bound, in milliseconds in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_request_timeout_ms`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_request_timeout_ms(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| millis(l.request_timeout))
    })
}

/// Read how long a write may make no progress, in milliseconds in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_write_timeout_ms`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_write_timeout_ms(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| millis(l.write_timeout))
    })
}

/// Read the slowest a client may take a response, in bytes a second (0: off) in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_min_send_rate`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_min_send_rate(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| l.min_send_rate)
    })
}

/// Read each connection's send buffer in the kernel, in bytes (0: the kernel's own sizing) in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_send_buffer`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_send_buffer(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| l.send_buffer)
    })
}

/// Read the largest request head, in bytes in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_max_header_bytes`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_max_header_bytes(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| l.max_header_bytes)
    })
}

/// Read the most header lines in one request in effect on the builder into `*out`: the default, or what
/// `tst_hls_publisher_builder_from_url` or `tst_hls_publisher_builder_max_headers`
/// set last.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if either pointer is null.
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `out` must point to a writable
/// `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_get_max_headers(
    b: *const TstHlsPublisherBuilder,
    out: *mut u64,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || unsafe {
        read_limit(b, out, |l| l.max_headers)
    })
}

/// Replace the builder's accumulated config by parsing an `hls://` or
/// `hlss://` URL (e.g., `"hls://127.0.0.1:9100?mode=vod&playlist_window=10"`).
///
/// Any prior setter calls on this builder are discarded — `from_url`
/// reseeds the whole config from the URL.
///
/// Returns 0 on success, `TST_E_INVALID_CONFIG` if `b` is null, or
/// `TST_E_HLS_CONFIG` if `url` is null / not valid UTF-8 / not a valid
/// HLS URL (the builder's prior inner is preserved on parse failure).
///
/// # Safety
///
/// `b` must be a valid non-freed builder. `url` must be a NUL-terminated C
/// string valid for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_from_url(
    b: *mut TstHlsPublisherBuilder,
    url: *const c_char,
) -> libc::c_int {
    crate::panic::ffi_catch(TstError::Internal as i32, || {
        let Some(builder) = (unsafe { b.as_mut() }) else {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return TstError::InvalidConfig as i32;
        };
        let Some(url_str) = (unsafe { crate::c_str::parse_c_str(url, TstError::HlsConfig, "url") })
        else {
            return TstError::HlsConfig as i32;
        };
        match HlsPublisherBuilder::from_url(url_str) {
            Ok(parsed) => {
                builder.inner = Some(parsed);
                0
            }
            Err(e) => {
                // Preserve the prior inner on failure.
                set_last_error(TstError::HlsConfig, &format!("hls url parse: {e}"));
                TstError::HlsConfig as i32
            }
        }
    })
}

// ---------------------------------------------------------------------------
// build
// ---------------------------------------------------------------------------

/// Consume the builder and construct the HLS publisher (binds the HTTP
/// server immediately). Returns `NULL` on error; check
/// `tst_get_last_error()` for the negative code.
///
/// On success the builder is consumed — do **not** call
/// `tst_hls_publisher_builder_free` afterward. On failure the builder is
/// still consumed (the `Box` is reclaimed); allocate a fresh one to retry.
/// The returned `TstPublisher` must be freed with `tst_publisher_free`.
///
/// A builder configured with `enable_tls` works in a build with the `tls`
/// feature (`TST_HAS_TLS`); without it this fails with `TST_E_HLS_TLS`.
///
/// # Safety
///
/// `b` must be a valid non-freed `*mut TstHlsPublisherBuilder`. The
/// returned handle must eventually be freed with `tst_publisher_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tst_hls_publisher_builder_build(
    b: *mut TstHlsPublisherBuilder,
) -> *mut TstPublisher {
    crate::panic::ffi_catch(std::ptr::null_mut(), || {
        if b.is_null() {
            set_last_error(TstError::InvalidConfig, "null hls builder pointer");
            return std::ptr::null_mut();
        }
        // Consume the builder Box regardless of outcome.
        let mut boxed = unsafe { Box::from_raw(b) };
        let Some(inner) = boxed.inner.take() else {
            set_last_error(TstError::HlsConfig, "hls builder already consumed");
            return std::ptr::null_mut();
        };
        match inner.build() {
            Ok(hls) => Box::into_raw(Box::new(TstPublisher::new(PublisherImpl::Hls(hls)))),
            Err(e) => {
                crate::error::record_with_context(e, "hls build");
                std::ptr::null_mut()
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::null_entry_tests;

    null_entry_tests! {
        null_free_is_safe => no_crash { tst_hls_publisher_builder_free(std::ptr::null_mut()) };
        null_bind_returns_invalid_config => invalid_config {
            tst_hls_publisher_builder_bind(std::ptr::null_mut(), std::ptr::null())
        };
        null_build_returns_null => null { tst_hls_publisher_builder_build(std::ptr::null_mut()) };
    }

    #[test]
    fn new_then_free_is_safe() {
        let b = unsafe { tst_hls_publisher_builder_new() };
        assert!(!b.is_null());
        unsafe { tst_hls_publisher_builder_free(b) };
    }

    #[test]
    fn bad_bind_addr_returns_hls_config() {
        let b = unsafe { tst_hls_publisher_builder_new() };
        let bad = std::ffi::CString::new("not-an-addr").unwrap();
        let rc = unsafe { tst_hls_publisher_builder_bind(b, bad.as_ptr()) };
        assert_eq!(rc, TstError::HlsConfig as i32);
        unsafe { tst_hls_publisher_builder_free(b) };
    }

    #[test]
    fn invalid_mode_returns_hls_config() {
        let b = unsafe { tst_hls_publisher_builder_new() };
        let rc = unsafe { tst_hls_publisher_builder_mode(b, 99) };
        assert_eq!(rc, TstError::HlsConfig as i32);
        unsafe { tst_hls_publisher_builder_free(b) };
    }

    type Setter = unsafe extern "C" fn(*mut TstHlsPublisherBuilder, u64) -> libc::c_int;
    type Getter = unsafe extern "C" fn(*const TstHlsPublisherBuilder, *mut u64) -> libc::c_int;

    /// The seven limits, each set to a value no other holds.
    const DISTINCT_URL: &str = "hls://127.0.0.1:0?max_connections=5&request_timeout=1500\
         &write_timeout=2500&min_send_rate=1000&send_buffer=4096&max_header_bytes=2048\
         &max_headers=10";
    const FROM_URL: [u64; 7] = [5, 1500, 2500, 1000, 4096, 2048, 10];

    const SETTERS: [Setter; 7] = [
        tst_hls_publisher_builder_max_connections,
        tst_hls_publisher_builder_request_timeout_ms,
        tst_hls_publisher_builder_write_timeout_ms,
        tst_hls_publisher_builder_min_send_rate,
        tst_hls_publisher_builder_send_buffer,
        tst_hls_publisher_builder_max_header_bytes,
        tst_hls_publisher_builder_max_headers,
    ];
    const GETTERS: [Getter; 7] = [
        tst_hls_publisher_builder_get_max_connections,
        tst_hls_publisher_builder_get_request_timeout_ms,
        tst_hls_publisher_builder_get_write_timeout_ms,
        tst_hls_publisher_builder_get_min_send_rate,
        tst_hls_publisher_builder_get_send_buffer,
        tst_hls_publisher_builder_get_max_header_bytes,
        tst_hls_publisher_builder_get_max_headers,
    ];

    fn from_url(b: *mut TstHlsPublisherBuilder, url: &str) {
        let url = std::ffi::CString::new(url).unwrap();
        assert_eq!(
            unsafe { tst_hls_publisher_builder_from_url(b, url.as_ptr()) },
            0
        );
    }

    fn read_all(b: *mut TstHlsPublisherBuilder) -> [u64; 7] {
        GETTERS.map(|get| {
            let mut v = u64::MAX;
            assert_eq!(unsafe { get(b, &mut v) }, 0);
            v
        })
    }

    /// Each getter reads its own limit: the defaults, then a URL's.
    #[test]
    fn each_limit_getter_reads_its_own_limit() {
        let b = unsafe { tst_hls_publisher_builder_new() };
        let d = HttpLimits::default();
        assert_eq!(
            read_all(b),
            [
                d.max_connections,
                millis(d.request_timeout),
                millis(d.write_timeout),
                d.min_send_rate,
                d.send_buffer,
                d.max_header_bytes,
                d.max_headers,
            ]
        );
        from_url(b, DISTINCT_URL);
        assert_eq!(read_all(b), FROM_URL);
        unsafe { tst_hls_publisher_builder_free(b) };
    }

    /// Each limit setter sets its own limit and keeps the six others, those
    /// a URL named included.
    #[test]
    fn each_limit_setter_sets_its_limit_and_keeps_the_others() {
        for (i, set) in SETTERS.into_iter().enumerate() {
            let b = unsafe { tst_hls_publisher_builder_new() };
            from_url(b, DISTINCT_URL);
            assert_eq!(unsafe { set(b, 777) }, 0);
            let mut want = FROM_URL;
            want[i] = 777;
            assert_eq!(read_all(b), want, "setter {i}");
            unsafe { tst_hls_publisher_builder_free(b) };
        }
    }

    /// The later call wins: a URL replaces the limits set before it, and a
    /// setter after a URL changes its one limit.
    #[test]
    fn a_later_from_url_replaces_the_limits_set_before_it() {
        let b = unsafe { tst_hls_publisher_builder_new() };
        assert_eq!(
            unsafe { tst_hls_publisher_builder_max_connections(b, 777) },
            0
        );
        from_url(b, DISTINCT_URL);
        assert_eq!(read_all(b), FROM_URL);
        assert_eq!(
            unsafe { tst_hls_publisher_builder_max_connections(b, 777) },
            0
        );
        let mut want = FROM_URL;
        want[0] = 777;
        assert_eq!(read_all(b), want);
        unsafe { tst_hls_publisher_builder_free(b) };
    }

    #[test]
    fn a_limit_getter_refuses_a_null_pointer() {
        let b = unsafe { tst_hls_publisher_builder_new() };
        for get in GETTERS {
            let mut v = 0;
            assert_eq!(
                unsafe { get(std::ptr::null(), &mut v) },
                TstError::InvalidConfig as i32
            );
            assert_eq!(
                unsafe { get(b, std::ptr::null_mut()) },
                TstError::InvalidConfig as i32
            );
        }
        assert_eq!(
            unsafe { tst_hls_publisher_builder_no_server(std::ptr::null_mut()) },
            TstError::InvalidConfig as i32
        );
        unsafe { tst_hls_publisher_builder_free(b) };
    }
}
