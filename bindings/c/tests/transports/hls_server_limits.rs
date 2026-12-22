//! The HLS server's limits and statistics through the C ABI: one setter and
//! one getter per limit, the URL keys, a publisher without a server, and the
//! three statistics getters, driven over real sockets on loopback.
//!
//! A client that connects and sends nothing is an idle connection: at the
//! cap a newcomer takes its place, which the server counts.
#![cfg(feature = "hls")]

use std::ffi::CString;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::common::{last_error_msg, scaled};
use tstrans::error::{TstError, tst_get_last_error};
use tstrans::hls::{
    TstHlsPublisherBuilder, TstMuxPublisher, TstPublisher, tst_hls_publisher_builder_basic_auth,
    tst_hls_publisher_builder_bind, tst_hls_publisher_builder_build,
    tst_hls_publisher_builder_cors_origin, tst_hls_publisher_builder_free,
    tst_hls_publisher_builder_from_url, tst_hls_publisher_builder_get_max_connections,
    tst_hls_publisher_builder_get_request_timeout_ms, tst_hls_publisher_builder_max_connections,
    tst_hls_publisher_builder_max_header_bytes, tst_hls_publisher_builder_max_headers,
    tst_hls_publisher_builder_min_send_rate, tst_hls_publisher_builder_new,
    tst_hls_publisher_builder_no_server, tst_hls_publisher_builder_output_dir,
    tst_hls_publisher_builder_request_timeout_ms, tst_hls_publisher_builder_send_buffer,
    tst_hls_publisher_builder_write_timeout_ms, tst_hls_publisher_finish_serving,
    tst_hls_publisher_get_server_stats, tst_hls_publisher_local_addr, tst_hls_server_handle_free,
    tst_hls_server_handle_get_server_stats, tst_hls_server_handle_local_addr,
    tst_hls_server_handle_shutdown, tst_mux_publisher_finish_into_publisher,
    tst_mux_publisher_get_server_stats, tst_mux_publisher_send_video,
    tst_mux_publisher_with_config_hls, tst_publisher_cut_segment, tst_publisher_finish,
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

/// One per-limit setter, as a function pointer, so a test can walk all seven.
type LimitSetter = unsafe extern "C" fn(*mut TstHlsPublisherBuilder, u64) -> std::ffi::c_int;

const LIMIT_SETTERS: [(&str, LimitSetter); 7] = [
    ("max_connections", tst_hls_publisher_builder_max_connections),
    (
        "request_timeout_ms",
        tst_hls_publisher_builder_request_timeout_ms,
    ),
    (
        "write_timeout_ms",
        tst_hls_publisher_builder_write_timeout_ms,
    ),
    ("min_send_rate", tst_hls_publisher_builder_min_send_rate),
    ("send_buffer", tst_hls_publisher_builder_send_buffer),
    (
        "max_header_bytes",
        tst_hls_publisher_builder_max_header_bytes,
    ),
    ("max_headers", tst_hls_publisher_builder_max_headers),
];

#[test]
fn null_arguments_are_refused_inside_the_boundary() {
    let invalid = TstError::InvalidConfig as i32;
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let mut s = TstHlsServerStats::default();
    unsafe {
        for (name, set) in LIMIT_SETTERS {
            assert_eq!(set(std::ptr::null_mut(), 1), invalid, "{name}");
        }
        assert_eq!(
            tst_hls_publisher_get_server_stats(std::ptr::null_mut(), &mut s),
            invalid
        );
        assert_eq!(
            tst_hls_server_handle_get_server_stats(std::ptr::null_mut(), &mut s),
            invalid
        );
        assert_eq!(
            tst_mux_publisher_get_server_stats(std::ptr::null_mut(), &mut s),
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
fn the_cap_setter_sets_the_same_cap_as_the_url_key() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_connections(builder, 1) },
        0
    );
    let (publisher, addr) = serving(builder);
    evict_one_idle_client(publisher, addr);
    let s = stats(publisher);
    assert_eq!((s.connections_accepted, s.connections_evicted), (2, 1));
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn the_cap_setter_changes_the_cap_the_url_named() {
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
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_connections(builder, 8) },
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
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_header_bytes(builder, 256) },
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
    let bad: [(LimitSetter, u64); 7] = [
        (tst_hls_publisher_builder_max_connections, 0),
        (tst_hls_publisher_builder_request_timeout_ms, 0),
        (tst_hls_publisher_builder_write_timeout_ms, 0),
        (tst_hls_publisher_builder_max_header_bytes, 0),
        (tst_hls_publisher_builder_max_headers, 0),
        (tst_hls_publisher_builder_max_header_bytes, 64 * 1024 + 1),
        (tst_hls_publisher_builder_max_headers, 1025),
    ];
    for (i, (set, v)) in bad.into_iter().enumerate() {
        let builder = builder_on_loopback(dir.path());
        assert_eq!(unsafe { set(builder, v) }, 0);
        let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
        assert!(publisher.is_null(), "case {i} built");
        assert_eq!(unsafe { tst_get_last_error() }, TstError::HlsConfig as i32);
    }
}

/// Connect, send nothing, and time how long the server takes to close.
fn time_until_closed(addr: SocketAddr) -> Duration {
    let start = Instant::now();
    let mut c = TcpStream::connect(addr).expect("connect");
    c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut buf = [0u8; 64];
    while matches!(c.read(&mut buf), Ok(n) if n > 0) {}
    start.elapsed()
}

#[test]
fn one_limit_changed_keeps_the_others_the_url_named() {
    let dir = tempfile::tempdir().unwrap();
    let builder = unsafe { tst_hls_publisher_builder_new() };
    let url = CString::new(format!(
        "hls://127.0.0.1:0?request_timeout=1500&max_connections=4&output_dir={}",
        dir.path().to_str().unwrap()
    ))
    .unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(builder, url.as_ptr()) },
        0
    );
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_connections(builder, 8) },
        0
    );
    let (publisher, addr) = serving(builder);
    let took = time_until_closed(addr);
    assert!(
        took >= Duration::from_millis(1400) && took < scaled(Duration::from_secs(6)),
        "the idle connection was closed after {took:?}"
    );
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn each_limit_setter_keeps_the_limits_it_does_not_name() {
    // A builder whose request timeout comes from the URL keeps it through a
    // call of every other setter, each with a value the server takes.
    let dir = tempfile::tempdir().unwrap();
    let builder = unsafe { tst_hls_publisher_builder_new() };
    let url = CString::new(format!(
        "hls://127.0.0.1:0?request_timeout=1500&output_dir={}",
        dir.path().to_str().unwrap()
    ))
    .unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(builder, url.as_ptr()) },
        0
    );
    let values = [8, 0, 20_000, 0, 0, 8 * 1024, 32];
    for ((name, set), v) in LIMIT_SETTERS.into_iter().zip(values) {
        if name == "request_timeout_ms" {
            continue;
        }
        assert_eq!(unsafe { set(builder, v) }, 0, "{name}");
    }
    let (publisher, addr) = serving(builder);
    let took = time_until_closed(addr);
    assert!(
        took >= Duration::from_millis(1400) && took < scaled(Duration::from_secs(6)),
        "the idle connection was closed after {took:?}"
    );
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn the_handle_of_finish_serving_reads_the_same_counters() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let (publisher, addr) = serving(builder);
    assert!(get_playlist(addr).starts_with("HTTP/1.1 200"));
    assert_eq!(stats(publisher).connections_accepted, 1);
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
    assert_eq!(
        unsafe { tst_hls_server_handle_get_server_stats(handle, &mut s) },
        0
    );
    assert_eq!(s.connections_accepted, 1);
    assert!(get_playlist(addr).starts_with("HTTP/1.1 200"));
    assert_eq!(
        unsafe { tst_hls_server_handle_get_server_stats(handle, &mut s) },
        0
    );
    assert_eq!(s.connections_accepted, 2);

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

/// A one-video mux publisher over `builder`'s publisher, and the server's
/// address (read before the shell takes the publisher).
fn mux_over(builder: *mut TstHlsPublisherBuilder) -> (*mut TstMuxPublisher, SocketAddr) {
    use tstrans::config::streams::{TstVideoCodec, tst_mux_config_add_video_stream};
    use tstrans::config::{tst_mux_config_add_program, tst_mux_config_free, tst_mux_config_new};

    let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
    assert!(!publisher.is_null(), "build failed: {}", unsafe {
        tst_get_last_error()
    });
    let mut buf = [0 as std::ffi::c_char; 64];
    assert!(unsafe { tst_hls_publisher_local_addr(publisher, buf.as_mut_ptr(), buf.len()) } > 0);
    let addr = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let cfg = unsafe { tst_mux_config_new() };
    let prog = unsafe { tst_mux_config_add_program(cfg, 1, 0x1000) };
    assert_eq!(
        unsafe { tst_mux_config_add_video_stream(cfg, prog, 0x100, TstVideoCodec::H264 as i32) },
        0
    );
    let mp = unsafe { tst_mux_publisher_with_config_hls(publisher, cfg) };
    unsafe { tst_mux_config_free(cfg) };
    assert!(!mp.is_null(), "with_config_hls: {}", unsafe {
        tst_get_last_error()
    });
    (mp, addr)
}

fn mux_stats(mp: *mut TstMuxPublisher) -> TstHlsServerStats {
    let mut s = TstHlsServerStats::default();
    assert_eq!(
        unsafe { tst_mux_publisher_get_server_stats(mp, &mut s) },
        0,
        "mux get_server_stats: {}",
        unsafe { tst_get_last_error() }
    );
    s
}

#[test]
fn a_mux_publisher_counts_requests_while_the_stream_is_live() {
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
    let (mp, addr) = mux_over(builder);
    let idr: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x33];
    for i in 0..3i64 {
        assert_eq!(
            unsafe { tst_mux_publisher_send_video(mp, idr.as_ptr(), idr.len(), i * 3000, i == 0) },
            0,
            "send_video: {}",
            unsafe { tst_get_last_error() }
        );
    }
    assert_eq!(mux_stats(mp).connections_accepted, 0);
    {
        let _idle = TcpStream::connect(addr).expect("connect");
        wait_until("the first accept", || {
            mux_stats(mp).connections_accepted == 1
        });
        assert!(get_playlist(addr).starts_with("HTTP/1.1 "));
        wait_until("the eviction", || mux_stats(mp).connections_evicted == 1);
    }
    let publisher = unsafe { tst_mux_publisher_finish_into_publisher(mp) };
    assert!(!publisher.is_null());
    let after = stats(publisher);
    assert_eq!(
        (after.connections_accepted, after.connections_evicted),
        (2, 1)
    );
    unsafe { tst_publisher_free(publisher) };
}

/// The CORS setter reaches the server: a preflight is answered before auth,
/// and a refused request says which origin may read the refusal.
#[test]
fn cors_origin_answers_a_preflight_before_auth_and_marks_every_response() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let (user, pass) = (c"viewer", c"hunter2");
    assert_eq!(
        unsafe { tst_hls_publisher_builder_basic_auth(builder, user.as_ptr(), pass.as_ptr()) },
        0
    );
    let origin = c"https://ui.example";
    assert_eq!(
        unsafe { tst_hls_publisher_builder_cors_origin(builder, origin.as_ptr()) },
        0
    );
    let (publisher, addr) = serving(builder);
    for (request, status) in [
        (
            "OPTIONS /playlist.m3u8 HTTP/1.1\r\nOrigin: https://ui.example\r\n\
             Access-Control-Request-Method: GET\r\n",
            "204",
        ),
        ("GET /playlist.m3u8 HTTP/1.1\r\n", "401"),
    ] {
        let mut c = TcpStream::connect(addr).expect("connect");
        c.set_read_timeout(Some(scaled(Duration::from_secs(10))))
            .unwrap();
        c.write_all(format!("{request}Host: x\r\nConnection: close\r\n\r\n").as_bytes())
            .unwrap();
        let mut reply = String::new();
        c.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
        assert!(
            reply.contains("access-control-allow-origin: https://ui.example\r\n"),
            "{reply}"
        );
    }
    unsafe { tst_publisher_free(publisher) };
}

#[test]
fn cors_origin_refuses_text_that_is_no_origin_at_build() {
    let dir = tempfile::tempdir().unwrap();
    for bad in [
        c"",
        c"ui.example",
        c"https://ui.example/",
        c"https://UI.example",
        c"https://ui.example:443",
        c"http://ui.example:80",
        c"https://a.example\r\nX: 1",
    ] {
        for no_server in [false, true] {
            let builder = builder_on_loopback(dir.path());
            assert_eq!(
                unsafe { tst_hls_publisher_builder_cors_origin(builder, bad.as_ptr()) },
                0
            );
            if no_server {
                assert_eq!(unsafe { tst_hls_publisher_builder_no_server(builder) }, 0);
            }
            let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
            assert_eq!(!publisher.is_null(), no_server, "{bad:?}");
            if publisher.is_null() {
                assert_eq!(unsafe { tst_get_last_error() }, TstError::HlsConfig as i32);
                assert!(last_error_msg().contains("cors_origin"), "{bad:?}");
            } else {
                unsafe { tst_publisher_free(publisher) };
            }
        }
    }
    let builder = builder_on_loopback(dir.path());
    assert_eq!(
        unsafe { tst_hls_publisher_builder_cors_origin(builder, std::ptr::null()) },
        TstError::HlsConfig as i32
    );
    assert_eq!(
        unsafe { tst_hls_publisher_builder_cors_origin(std::ptr::null_mut(), c"*".as_ptr()) },
        TstError::InvalidConfig as i32
    );
    unsafe { tst_hls_publisher_builder_free(builder) };
}

/// Basic credentials the server cannot check are refused at build.
#[test]
fn basic_auth_refuses_an_empty_or_colon_credential_at_build() {
    let dir = tempfile::tempdir().unwrap();
    for (user, pass) in [("", "hunter2"), ("viewer", ""), ("vie:wer", "hunter2")] {
        let builder = builder_on_loopback(dir.path());
        let (u, p) = (CString::new(user).unwrap(), CString::new(pass).unwrap());
        assert_eq!(
            unsafe { tst_hls_publisher_builder_basic_auth(builder, u.as_ptr(), p.as_ptr()) },
            0
        );
        let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
        assert!(publisher.is_null(), "{user:?} / {pass:?} built");
        assert_eq!(unsafe { tst_get_last_error() }, TstError::HlsConfig as i32);
    }
}

#[test]
fn basic_auth_takes_a_colon_in_the_password() {
    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    let (u, p) = (
        CString::new("viewer").unwrap(),
        CString::new("a:b").unwrap(),
    );
    assert_eq!(
        unsafe { tst_hls_publisher_builder_basic_auth(builder, u.as_ptr(), p.as_ptr()) },
        0
    );
    let (publisher, addr) = serving(builder);
    let get = |auth: Option<&str>| {
        let mut c = TcpStream::connect(addr).expect("connect");
        c.set_read_timeout(Some(scaled(Duration::from_secs(10))))
            .unwrap();
        let header = auth
            .map(|a| format!("Authorization: Basic {a}\r\n"))
            .unwrap_or_default();
        c.write_all(
            format!("GET /playlist.m3u8 HTTP/1.1\r\nHost: x\r\n{header}Connection: close\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
        let mut reply = String::new();
        c.read_to_string(&mut reply).unwrap();
        reply
    };
    // base64("viewer:a:b") and base64("viewer:a").
    assert!(get(None).starts_with("HTTP/1.1 401"));
    assert!(get(Some("dmlld2VyOmE6Yg==")).starts_with("HTTP/1.1 200"));
    assert!(get(Some("dmlld2VyOmE=")).starts_with("HTTP/1.1 401"));
    unsafe { tst_publisher_free(publisher) };
}

/// A files-only publisher has no server: its server-stats getter and the
/// mux publisher's over it answer `TST_E_HLS_CONFIG`, and the server
/// settings it was given (an empty credential, a zero cap) are not checked.
#[test]
fn a_publisher_built_without_a_server_reads_no_server_stats() {
    use tstrans::config::streams::{TstVideoCodec, tst_mux_config_add_video_stream};
    use tstrans::config::{tst_mux_config_add_program, tst_mux_config_free, tst_mux_config_new};

    let dir = tempfile::tempdir().unwrap();
    let builder = builder_on_loopback(dir.path());
    assert_eq!(unsafe { tst_hls_publisher_builder_no_server(builder) }, 0);
    let (user, pass) = (CString::new("").unwrap(), CString::new("").unwrap());
    assert_eq!(
        unsafe { tst_hls_publisher_builder_basic_auth(builder, user.as_ptr(), pass.as_ptr()) },
        0
    );
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_connections(builder, 0) },
        0
    );
    let publisher = unsafe { tst_hls_publisher_builder_build(builder) };
    assert!(!publisher.is_null(), "build failed: {}", last_error_msg());
    let mut s = TstHlsServerStats::default();
    assert_eq!(
        unsafe { tst_hls_publisher_get_server_stats(publisher, &mut s) },
        TstError::HlsConfig as i32
    );
    assert!(
        last_error_msg().contains("without a server"),
        "{}",
        last_error_msg()
    );

    let cfg = unsafe { tst_mux_config_new() };
    let prog = unsafe { tst_mux_config_add_program(cfg, 1, 0x1000) };
    assert_eq!(
        unsafe { tst_mux_config_add_video_stream(cfg, prog, 0x100, TstVideoCodec::H264 as i32) },
        0
    );
    let mp = unsafe { tst_mux_publisher_with_config_hls(publisher, cfg) };
    unsafe { tst_mux_config_free(cfg) };
    assert!(!mp.is_null(), "with_config_hls: {}", last_error_msg());
    assert_eq!(
        unsafe { tst_mux_publisher_get_server_stats(mp, &mut s) },
        TstError::HlsConfig as i32
    );
    let publisher = unsafe { tst_mux_publisher_finish_into_publisher(mp) };
    assert!(!publisher.is_null());
    unsafe { tst_publisher_free(publisher) };
}

/// A URL after `no_server` replaces it, as it replaces every setting: the
/// publisher built serves and reads its counters.
#[test]
fn a_later_url_brings_the_server_back() {
    let dir = tempfile::tempdir().unwrap();
    let builder = unsafe { tst_hls_publisher_builder_new() };
    assert_eq!(unsafe { tst_hls_publisher_builder_no_server(builder) }, 0);
    let url = CString::new(format!(
        "hls://127.0.0.1:0?output_dir={}",
        dir.path().to_str().expect("utf8 path")
    ))
    .unwrap();
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(builder, url.as_ptr()) },
        0
    );
    let (publisher, addr) = serving(builder);
    assert!(get_playlist(addr).contains("#EXTM3U"));
    assert_eq!(stats(publisher).connections_accepted, 1);
    unsafe { tst_publisher_free(publisher) };
}

/// The later call wins, in both orders: a URL replaces the limits set
/// before it; a setter after the URL changes its one limit.
#[test]
fn the_later_of_a_url_and_a_limit_setter_wins() {
    let read = |b: *mut TstHlsPublisherBuilder| {
        let (mut cap, mut idle) = (0u64, 0u64);
        assert_eq!(
            unsafe { tst_hls_publisher_builder_get_max_connections(b, &mut cap) },
            0
        );
        assert_eq!(
            unsafe { tst_hls_publisher_builder_get_request_timeout_ms(b, &mut idle) },
            0
        );
        (cap, idle)
    };
    let url = CString::new("hls://127.0.0.1:0?request_timeout=1500&max_connections=4").unwrap();

    let b = unsafe { tst_hls_publisher_builder_new() };
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_connections(b, 9) },
        0
    );
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(b, url.as_ptr()) },
        0
    );
    assert_eq!(read(b), (4, 1500));
    unsafe { tstrans::hls::tst_hls_publisher_builder_free(b) };

    let b = unsafe { tst_hls_publisher_builder_new() };
    assert_eq!(
        unsafe { tst_hls_publisher_builder_from_url(b, url.as_ptr()) },
        0
    );
    assert_eq!(
        unsafe { tst_hls_publisher_builder_max_connections(b, 9) },
        0
    );
    assert_eq!(read(b), (9, 1500));
    unsafe { tstrans::hls::tst_hls_publisher_builder_free(b) };
}
