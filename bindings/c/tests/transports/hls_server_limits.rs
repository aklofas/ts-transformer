//! The HLS server's limits and statistics through the C ABI: the limits
//! struct and its builder setter, the URL keys, and the two statistics
//! getters, driven over real sockets on loopback.
//!
//! A client that connects and sends nothing is an idle connection: at the
//! cap a newcomer takes its place, which the server counts.
#![cfg(feature = "hls")]

use std::ffi::CString;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::common::scaled;
use tstrans::error::{TstError, tst_get_last_error};
use tstrans::hls::{
    TstHlsHttpLimits, TstHlsPublisherBuilder, TstPublisher, tst_hls_http_limits_default,
    tst_hls_publisher_builder_bind, tst_hls_publisher_builder_build,
    tst_hls_publisher_builder_from_url, tst_hls_publisher_builder_http_limits,
    tst_hls_publisher_builder_new, tst_hls_publisher_builder_output_dir,
    tst_hls_publisher_finish_serving, tst_hls_publisher_get_server_stats,
    tst_hls_publisher_local_addr, tst_hls_server_handle_free,
    tst_hls_server_handle_get_server_stats, tst_hls_server_handle_local_addr,
    tst_hls_server_handle_shutdown, tst_publisher_cut_segment, tst_publisher_finish,
    tst_publisher_free, tst_publisher_push_ts,
};
use tstrans::stats::TstHlsServerStats;

fn builder_on_loopback(dir: &std::path::Path) -> *mut TstHlsPublisherBuilder {
    let builder = unsafe { tst_hls_publisher_builder_new() };
    let bind = CString::new("127.0.0.1:0").unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_bind(builder, bind.as_ptr()) },
        0
    );
    let out_c = CString::new(dir.to_str().expect("utf8 path")).unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_output_dir(builder, out_c.as_ptr()) },
        0
    );
    builder
}

/// Build, then push one segment so the playlist has something to serve.
fn serving(builder: *mut TstHlsPublisherBuilder) -> (*mut TstPublisher, SocketAddr) {
    let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
    assert!(!publisher.is_null(), "build failed: {}", unsafe {
        tst_get_last_error()
    });
    let pkt = crate::hls_publish_smoke::null_ts_packet();
    assert_eq!(
        unsafe { tst_publisher_push_ts(publisher, pkt.as_ptr(), pkt.len()) },
        0
    );
    assert_eq!(unsafe { tst_publisher_cut_segment(publisher) }, 0);
    let mut buf = [0 as std::ffi::c_char; 64];
    assert!(unsafe { tst_hls_publisher_local_addr(publisher, buf.as_mut_ptr(), buf.len()) } > 0);
    let addr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .unwrap()
        .parse()
        .expect("local_addr parses");
    (publisher, addr)
}

fn stats(p: *mut TstPublisher) -> TstHlsServerStats {
    let mut s = TstHlsServerStats::default();
    assert_eq!(
        unsafe { tst_hls_publisher_get_server_stats(p, &mut s) },
        0,
        "get_server_stats: {}",
        unsafe { tst_get_last_error() }
    );
    s
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn get_playlist(addr: SocketAddr) -> String {
    let mut c = TcpStream::connect(addr).expect("connect");
    c.set_read_timeout(Some(scaled(Duration::from_secs(10))))
        .unwrap();
    c.write_all(b"GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut body = String::new();
    c.read_to_string(&mut body).unwrap();
    body
}

/// Hold the one place of a one-connection server with a silent client, then
/// fetch the playlist from a second one.
fn evict_one_idle_client(p: *mut TstPublisher, addr: SocketAddr) {
    let _idle = TcpStream::connect(addr).expect("connect");
    wait_until("the first accept", || stats(p).connections_accepted == 1);
    assert!(get_playlist(addr).starts_with("HTTP/1.1 200"));
    wait_until("the eviction", || stats(p).connections_evicted == 1);
}

#[test]
fn the_default_limits_are_the_servers() {
    let mut l = TstHlsHttpLimits::default();
    assert_eq!(unsafe { tst_hls_http_limits_default(&mut l) }, 0);
    assert_eq!(
        (
            l.max_connections,
            l.request_timeout_ms,
            l.write_timeout_ms,
            l.min_send_rate,
            l.send_buffer,
            l.max_header_bytes,
            l.max_headers
        ),
        (256, 10_000, 30_000, 32 * 1024, 256 * 1024, 16 * 1024, 64)
    );
}

#[test]
fn null_arguments_are_refused_inside_the_boundary() {
    let invalid = TstError::InvalidConfig as i32;
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let l = TstHlsHttpLimits::default();
    let mut s = TstHlsServerStats::default();
    unsafe {
        assert_eq!(tst_hls_http_limits_default(std::ptr::null_mut()), invalid);
        assert_eq!(
            tst_hls_publisher_builder_http_limits(std::ptr::null_mut(), &l),
            invalid
        );
        assert_eq!(
            tst_hls_publisher_builder_http_limits(builder, std::ptr::null()),
            invalid
        );
        assert_eq!(
            tst_hls_publisher_get_server_stats(std::ptr::null_mut(), &mut s),
            invalid
        );
        assert_eq!(
            tst_hls_server_handle_get_server_stats(std::ptr::null_mut(), &mut s),
            invalid
        );
    }
    let (publisher, _) = serving(builder);
    assert_eq!(
        unsafe { tst_hls_publisher_get_server_stats(publisher, std::ptr::null_mut()) },
        invalid
    );
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn server_stats_count_a_request_and_an_eviction_with_the_cap_from_a_url() {
    let dir = tempfile::tempdir().unwrap();
    let builder = unsafe { tst_hls_publisher_builder_new() };
    let url = CString::new(format!(
        "hls://127.0.0.1:0?max_connections=1&output_dir={}",
        dir.path().to_str().unwrap()
    ))
    .unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(builder, url.as_ptr()) },
        0
    );
    let (publisher, addr) = serving(builder);
    let idle = stats(publisher);
    assert_eq!(
        [
            idle.connections_accepted,
            idle.connections_refused_cap,
            idle.connections_evicted,
            idle.request_timeouts,
            idle.heads_too_large,
            idle.write_timeouts,
            idle.accept_errors,
            idle.tls_handshake_failures,
            idle.auth_rejected
        ],
        [0; 9]
    );
    evict_one_idle_client(publisher, addr);
    let s = stats(publisher);
    assert_eq!(s.connections_accepted, 2);
    assert_eq!(s.connections_evicted, 1);
    assert_eq!(s.connections_refused_cap, 0);
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn the_limits_setter_sets_the_same_cap_as_the_url_key() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let mut l = TstHlsHttpLimits::default();
    assert_eq!(unsafe { tst_hls_http_limits_default(&mut l) }, 0);
    l.max_connections = 1;
    assert_eq!(
        unsafe { tst_hls_publisher_builder_http_limits(builder, &l) },
        0
    );
    let (publisher, addr) = serving(builder);
    evict_one_idle_client(publisher, addr);
    let s = stats(publisher);
    assert_eq!((s.connections_accepted, s.connections_evicted), (2, 1));
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn the_limits_setter_replaces_what_the_url_named() {
    let dir = tempfile::tempdir().unwrap();
    let builder = unsafe { tst_hls_publisher_builder_new() };
    let url = CString::new(format!(
        "hls://127.0.0.1:0?max_connections=1&output_dir={}",
        dir.path().to_str().unwrap()
    ))
    .unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(builder, url.as_ptr()) },
        0
    );
    let mut l = TstHlsHttpLimits::default();
    assert_eq!(unsafe { tst_hls_http_limits_default(&mut l) }, 0);
    l.max_connections = 8;
    assert_eq!(
        unsafe { tst_hls_publisher_builder_http_limits(builder, &l) },
        0
    );
    let (publisher, addr) = serving(builder);
    let _first = TcpStream::connect(addr).unwrap();
    let _second = TcpStream::connect(addr).unwrap();
    wait_until("two accepts", || stats(publisher).connections_accepted == 2);
    assert_eq!(stats(publisher).connections_evicted, 0);
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn a_head_over_the_limit_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let mut l = TstHlsHttpLimits::default();
    assert_eq!(unsafe { tst_hls_http_limits_default(&mut l) }, 0);
    l.max_header_bytes = 256;
    assert_eq!(
        unsafe { tst_hls_publisher_builder_http_limits(builder, &l) },
        0
    );
    let (publisher, addr) = serving(builder);
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(scaled(Duration::from_secs(10))))
        .unwrap();
    let head = format!(
        "GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(1024)
    );
    c.write_all(head.as_bytes()).unwrap();
    let mut buf = [0u8; 64];
    let n = c.read(&mut buf).unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 431"));
    wait_until("the 431 to count", || stats(publisher).heads_too_large == 1);
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn a_limit_the_server_cannot_run_with_is_refused_at_build() {
    let dir = tempfile::tempdir().unwrap();
    let mut base = TstHlsHttpLimits::default();
    assert_eq!(unsafe { tst_hls_http_limits_default(&mut base) }, 0);
    let bad = [
        TstHlsHttpLimits {
            max_connections: 0,
            ..base
        },
        TstHlsHttpLimits {
            request_timeout_ms: 0,
            ..base
        },
        TstHlsHttpLimits {
            write_timeout_ms: 0,
            ..base
        },
        TstHlsHttpLimits {
            max_header_bytes: 0,
            ..base
        },
        TstHlsHttpLimits {
            max_headers: 0,
            ..base
        },
        TstHlsHttpLimits {
            max_header_bytes: 64 * 1024 + 1,
            ..base
        },
        TstHlsHttpLimits {
            max_headers: 1025,
            ..base
        },
    ];
    for l in &bad {
        let builder = builder_on_loopback(dir.path());
        assert_eq!(
            unsafe { tst_hls_publisher_builder_http_limits(builder, l) },
            0
        );
        let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
        assert!(publisher.is_null());
        assert_eq!(unsafe { tst_get_last_error() }, TstError::HlsConfig as i32);
    }
}

#[test]
fn the_handle_of_finish_serving_reads_the_same_counters() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let (publisher, _) = serving(builder);
    let mut handle = std::ptr::null_mut();
    assert_eq!(
        unsafe { tst_hls_publisher_finish_serving(publisher, &mut handle) },
        0,
        "finish_serving: {}",
        unsafe { tst_get_last_error() }
    );
    // The finished publisher no longer reads statistics.
    let mut s = TstHlsServerStats::default();
    assert_eq!(
        unsafe { tst_hls_publisher_get_server_stats(publisher, &mut s) },
        TstError::HlsConfig as i32
    );
    unsafe { tst_publisher_free(publisher) };

    let mut buf = [0 as std::ffi::c_char; 64];
    assert!(unsafe { tst_hls_server_handle_local_addr(handle, buf.as_mut_ptr(), buf.len()) } > 0);
    let addr: SocketAddr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(get_playlist(addr).starts_with("HTTP/1.1 200"));
    assert_eq!(
        unsafe { tst_hls_server_handle_get_server_stats(handle, &mut s) },
        0
    );
    assert!(s.connections_accepted >= 1);

    assert_eq!(unsafe { tst_hls_server_handle_shutdown(handle) }, 0);
    assert_eq!(
        unsafe { tst_hls_server_handle_get_server_stats(handle, &mut s) },
        TstError::HlsConfig as i32
    );
    unsafe { tst_hls_server_handle_free(handle) };
}

#[test]
fn a_finished_publisher_reads_no_server_stats() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let (publisher, _) = serving(builder);
    assert_eq!(unsafe { tst_publisher_finish(publisher) }, 0);
    let mut s = TstHlsServerStats::default();
    assert_eq!(
        unsafe { tst_hls_publisher_get_server_stats(publisher, &mut s) },
        TstError::HlsConfig as i32
    );
    unsafe { tst_publisher_free(publisher) };
}
