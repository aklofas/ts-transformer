//! The DESCRIBE body names the address the client connected to.
//!
//! RFC 8866 §5.2: `o=`'s address is "an address of the machine from which
//! the session was created"; §5.7: a unicast `c=` names where the media
//! comes from. A server bound to a wildcard address must name the address
//! of the connection the request came in on, never `0.0.0.0` or `::`, and
//! an IPv4 client of a dual-stack listener must read an IPv4 address.

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use crate::fixtures::raw_rtsp::{header, make_muxer_cfg, request, scaled};
use tst_rtp::RtspServer;
use tst_test_helpers::capability::skip_unless_required;

/// A started server bound to `bind` with a unicast mount on `/live`, or
/// why it could not start.
fn served(bind: &str) -> Result<RtspServer, String> {
    let server = RtspServer::bind(bind).map_err(|e| format!("bind {bind}: {e}"))?;
    server
        .add_mount("/live", make_muxer_cfg())
        .map_err(|e| format!("add_mount: {e}"))?;
    server.start().map_err(|e| format!("start {bind}: {e}"))?;
    Ok(server)
}

/// The body of a DESCRIBE of `/live` sent to `to`, read over a raw socket.
fn describe_body(to: SocketAddr) -> std::io::Result<String> {
    let mut tcp = TcpStream::connect_timeout(&to, scaled(Duration::from_secs(5)))?;
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))?;
    let response = request(
        &mut tcp,
        &format!(
            "DESCRIBE rtsp://{to}/live RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n"
        ),
    );
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("a response head ends with CRLFCRLF");
    let len: usize = header(head, "Content-Length").parse().unwrap();
    let mut body = body.as_bytes().to_vec();
    while body.len() < len {
        let mut chunk = [0u8; 1024];
        let n = tcp.read(&mut chunk)?;
        assert!(n > 0, "the server closed before the whole body: {body:?}");
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8(body).unwrap())
}

/// The `o=` and `c=` lines of an SDP body.
fn origin_and_connection(body: &str) -> (&str, &str) {
    let line = |prefix: &str| {
        body.lines()
            .find(|l| l.starts_with(prefix))
            .unwrap_or_else(|| panic!("no {prefix} line in {body:?}"))
    };
    (line("o="), line("c="))
}

#[test]
fn a_wildcard_bound_server_describes_with_the_connections_address() {
    let server = served("rtsp://0.0.0.0:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let body = describe_body(SocketAddr::from(([127, 0, 0, 1], port))).unwrap();
    assert_eq!(
        origin_and_connection(&body),
        ("o=- 0 0 IN IP4 127.0.0.1", "c=IN IP4 127.0.0.1"),
        "{body}"
    );
    server.stop().ok();
}

#[test]
fn a_wildcard_bound_ipv6_server_describes_with_the_connections_address() {
    let server = match served("rtsp://[::]:0") {
        Ok(s) => s,
        Err(e) => return skip_unless_required("IPV6", format!("no IPv6 wildcard bind: {e}")),
    };
    let port = server.local_addr().unwrap().port();
    let to = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));
    let body = match describe_body(to) {
        Ok(b) => b,
        Err(e) => return skip_unless_required("IPV6", format!("no IPv6 loopback: {e}")),
    };
    assert_eq!(
        origin_and_connection(&body),
        ("o=- 0 0 IN IP6 ::1", "c=IN IP6 ::1"),
        "{body}"
    );
    server.stop().ok();
}

/// A listener on `[::]` takes IPv4 connections too where the host is dual
/// stack (Linux and macOS by default); such a connection's local address is
/// IPv4-mapped (`::ffff:127.0.0.1`), and the body names it as IPv4.
#[test]
fn a_dual_stack_bound_server_describes_an_ipv4_client_with_an_ipv4_address() {
    let server = match served("rtsp://[::]:0") {
        Ok(s) => s,
        Err(e) => return skip_unless_required("IPV6", format!("no IPv6 wildcard bind: {e}")),
    };
    let port = server.local_addr().unwrap().port();
    let body = match describe_body(SocketAddr::from(([127, 0, 0, 1], port))) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "SKIP: the [::] listener takes no IPv4 connection here (not dual stack): {e}"
            );
            return;
        }
    };
    assert_eq!(
        origin_and_connection(&body),
        ("o=- 0 0 IN IP4 127.0.0.1", "c=IN IP4 127.0.0.1"),
        "{body}"
    );
    server.stop().ok();
}

/// The same over `rtsps://`: the TLS session names its connection's
/// address too (read here through our client, from the unicast `c=`).
#[cfg(feature = "rtsp-server-tls")]
#[test]
fn a_wildcard_bound_rtsps_server_describes_with_the_connections_address() {
    use crate::fixtures::tls_certs::SelfSignedCert;
    let certs = SelfSignedCert::generate();
    let mut b = tst_rtp::RtspServerBuilder::new("rtsps://0.0.0.0:0").unwrap();
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    let server = b.build().unwrap();
    server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    let roots = tst_core::net::tls::load_root_store(certs.root_pem.as_bytes()).unwrap();
    let mut client = tst_rtp::RtspClientBuilder::new(&format!("rtsps://127.0.0.1:{port}/live"))
        .unwrap()
        .tls_root_certs(roots)
        .connect()
        .unwrap();
    let sdp = client.describe().unwrap();
    assert_eq!(
        sdp.session_connection.as_deref(),
        Some("127.0.0.1"),
        "{sdp:?}"
    );
    server.stop().ok();
}
