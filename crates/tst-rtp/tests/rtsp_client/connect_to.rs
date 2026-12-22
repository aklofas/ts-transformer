//! `RtspClientBuilder::connect_to`: the caller gives the addresses to dial,
//! and the URL's host stays the name.
//!
//! A `.invalid` name never resolves (RFC 6761), so a client that reaches a
//! loopback server under such a name proves that nothing was looked up.

use std::io::{ErrorKind, Write};
use std::net::{IpAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::sync::mpsc;
use std::time::Duration;

use tst_rtp::{RtspClientBuilder, RtspError, Sdp};
use tst_test_helpers::listener::has_accepted;
use tst_test_helpers::timing::scaled;

use crate::fixtures::raw_rtsp::try_header;
use crate::fixtures::raw_rtsp_server::{SDP_BODY, cseq_of, method_of};
use crate::setup_reply::next_request;
use crate::udp_session::{next_marker, ts_packet};

/// Windows takes about 2 s to refuse a loopback connect.
const REFUSAL_BUDGET: Duration = Duration::from_secs(6);

/// A listener on `ip` and its port.
fn listen_on(ip: IpAddr) -> (TcpListener, u16) {
    let l = TcpListener::bind((ip, 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

fn listener() -> (TcpListener, u16) {
    listen_on("127.0.0.1".parse().unwrap())
}

/// Serves one connection to `l`: each request it reads is sent on the
/// returned channel, then answered with the status line and headers
/// `answer` gives, or `200 OK` alone.
fn serve(
    l: TcpListener,
    answer: impl Fn(&str) -> Option<String> + Send + 'static,
) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut sock, _) = l.accept().unwrap();
        let mut leftover = Vec::new();
        while let Some(req) = next_request(&mut sock, &mut leftover) {
            let head = answer(&req).unwrap_or_else(|| "200 OK".into());
            let reply = format!("RTSP/1.0 {head}\r\nCSeq: {}\r\n\r\n", cseq_of(&req));
            let _ = tx.send(req);
            if sock.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    });
    rx
}

/// A builder for `camera.invalid:port` that is given `addrs`.
fn given(port: u16, query: &str, addrs: &[&str]) -> RtspClientBuilder {
    assert!(
        ("camera.invalid", port).to_socket_addrs().is_err(),
        "camera.invalid resolves on this machine: the test cannot prove that no lookup was made"
    );
    let addrs: Vec<IpAddr> = addrs.iter().map(|a| a.parse().unwrap()).collect();
    RtspClientBuilder::new(&format!("rtsp://camera.invalid:{port}/live{query}"))
        .unwrap()
        .no_auto_keepalive(true)
        .connect_timeout(REFUSAL_BUDGET)
        .connect_to(&addrs)
}

#[test]
fn the_request_uri_keeps_the_urls_host() {
    let (l, port) = listener();
    let requests = serve(l, |_| None);
    let mut client = given(port, "", &["127.0.0.1"]).connect().unwrap();
    client.options().unwrap();
    let request = requests.try_recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        format!("OPTIONS rtsp://camera.invalid:{port}/live RTSP/1.0")
    );
}

#[test]
fn a_list_that_names_no_host_to_dial_is_refused_before_any_socket() {
    let (l, port) = listener();
    for list in [
        &[][..],
        &["0.0.0.0"],
        &["::"],
        &["::ffff:0.0.0.0"],
        &["224.0.0.1"],
        &["ff02::1"],
        &["255.255.255.255"],
        &["127.0.0.1", "0.0.0.0"],
    ] {
        let r = given(port, "", list).connect();
        assert!(
            matches!(r, Err(RtspError::Io(ErrorKind::InvalidInput))),
            "{list:?}: {:?}",
            r.err()
        );
    }
    assert!(!has_accepted(&l));
}

#[test]
fn the_next_given_address_is_dialled_when_one_refuses() {
    let (l, port) = listener();
    let requests = serve(l, |_| None);
    let mut client = given(port, "", &["::1", "127.0.0.1"]).connect().unwrap();
    client.options().unwrap();
    assert!(requests.try_recv().is_ok());
}

#[test]
fn when_every_given_address_fails_the_error_is_the_connects() {
    // The listener holds the port on IPv4, so nothing else takes it on
    // `::1` while the test runs.
    let (_l, port) = listener();
    let r = given(port, "", &["::1"]).connect();
    assert!(
        matches!(r, Err(RtspError::Io(ErrorKind::ConnectionRefused))),
        "{:?}",
        r.err()
    );
}

/// The host resolves, and to an address that would answer: the dial ends at
/// the list all the same.
#[test]
fn a_host_that_resolves_is_not_dialled_after_the_given_addresses_fail() {
    let (l, port) = listener();
    for host in ["127.0.0.1", "localhost"] {
        let r = RtspClientBuilder::new(&format!("rtsp://{host}:{port}/live"))
            .unwrap()
            .no_auto_keepalive(true)
            .connect_timeout(REFUSAL_BUDGET)
            .connect_to(&["::1".parse().unwrap()])
            .connect();
        assert!(
            matches!(r, Err(RtspError::Io(ErrorKind::ConnectionRefused))),
            "{host}: {:?}",
            r.err()
        );
    }
    assert!(!has_accepted(&l));
}

/// A name's second address is dialled when its first refuses, without the
/// caller giving any. It needs a `localhost` with two addresses.
#[test]
fn a_resolved_names_next_address_is_dialled_when_one_refuses() {
    let resolved: Vec<IpAddr> = ("localhost", 0)
        .to_socket_addrs()
        .unwrap()
        .map(|a| a.ip())
        .collect();
    let second = resolved
        .iter()
        .find(|ip| **ip != resolved[0])
        .unwrap_or_else(|| {
            panic!(
                "`localhost` resolves to one address here: {resolved:?}. This test needs two, \
                 `::1` and `127.0.0.1`: add the missing one to this machine's hosts file"
            )
        });
    let (l, port) = listen_on(*second);
    let requests = serve(l, |_| None);
    let mut client = RtspClientBuilder::new(&format!("rtsp://localhost:{port}/live"))
        .unwrap()
        .no_auto_keepalive(true)
        .connect_timeout(REFUSAL_BUDGET)
        .connect()
        .unwrap();
    client.options().unwrap();
    assert!(requests.try_recv().is_ok());
}

/// A redirect is the caller's to follow: the address it names is not
/// dialled.
#[test]
fn a_redirect_is_returned_and_not_dialled() {
    let (elsewhere, other_port) = listener();
    let (l, port) = listener();
    let _requests = serve(l, move |req| {
        (method_of(req) == "DESCRIBE").then(|| {
            format!("302 Moved Temporarily\r\nLocation: rtsp://127.0.0.1:{other_port}/live")
        })
    });
    let mut client = given(port, "", &["127.0.0.1"]).connect().unwrap();
    let r = client.describe();
    assert!(
        matches!(r, Err(RtspError::Protocol { code: 302, .. })),
        "{r:?}"
    );
    assert!(!has_accepted(&elsewhere));
}

/// An address in the SETUP reply's `source=` still widens what a UDP
/// session takes: the session plays.
#[test]
fn a_udp_session_plays_from_a_source_address() {
    let (l, port) = listener();
    let (port_tx, rtp_port) = mpsc::channel::<u16>();
    let _requests = serve(l, move |req| {
        (method_of(req) == "SETUP").then(|| {
            let ports = try_header(req, "transport")
                .and_then(|t| {
                    t.split(';')
                        .find_map(|p| p.trim().strip_prefix("client_port="))
                })
                .expect("a UDP SETUP names its client_port")
                .to_string();
            port_tx
                .send(ports.split('-').next().unwrap().parse().unwrap())
                .unwrap();
            format!(
                "200 OK\r\nSession: S1;timeout=60\r\n\
                 Transport: RTP/AVP;unicast;client_port={ports};server_port=6970-6971;\
                 source=127.0.0.1"
            )
        })
    });
    let mut client = given(port, "?transport=udp&recv_timeout=5000", &["127.0.0.1"])
        .connect()
        .unwrap();
    let sdp = Sdp::parse(SDP_BODY).unwrap();
    let mut transport = client.setup_mp2t_auto(&sdp).unwrap().into_recv_transport();
    client.play().unwrap();
    let rtp_port = rtp_port
        .recv_timeout(scaled(Duration::from_secs(5)))
        .unwrap();
    UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .send_to(&ts_packet(1, 0x5150, b'A'), ("127.0.0.1", rtp_port))
        .unwrap();
    assert_eq!(next_marker(&mut transport), Some(b'A'));
}
