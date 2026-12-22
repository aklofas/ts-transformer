//! Loopback tests of `TcpTransportBuilder::connect_to`: the caller gives the
//! addresses to dial, and the URL's host stays the name.
//!
//! A `.invalid` name never resolves (RFC 6761), so a dial that reaches a
//! loopback listener under such a name proves that nothing was looked up.

use std::io::ErrorKind;
use std::net::{IpAddr, TcpListener, ToSocketAddrs};
use std::time::Duration;

use tst_tcp::error::TcpError;
use tst_tcp::url::TcpUrl;
use tst_tcp::{TcpConfig, TcpTransport, TcpTransportBuilder};
use tst_test_helpers::listener::{expect_connection, has_accepted};

/// Windows takes about 2 s to refuse a loopback connect.
const REFUSAL_BUDGET: Duration = Duration::from_secs(6);

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

/// A URL of the unresolvable name `host` at `port`.
fn url_of(scheme: &str, host: &str, port: u16) -> String {
    assert!(
        (host, port).to_socket_addrs().is_err(),
        "{host} resolves on this machine: the test cannot prove that no lookup was made"
    );
    format!("{scheme}://{host}:{port}")
}

fn builder(url: &str, addrs: &[&str]) -> TcpTransportBuilder {
    let addrs: Vec<IpAddr> = addrs.iter().map(|a| ip(a)).collect();
    let mut b = TcpTransportBuilder::from_url(url).unwrap();
    b.connect_to(&addrs).connect_timeout(REFUSAL_BUDGET);
    b
}

fn dial_error(b: &TcpTransportBuilder) -> TcpError {
    match b.build() {
        Ok(t) => panic!("connected to {}", t.peer()),
        Err(e) => e,
    }
}

fn listener() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

#[test]
fn a_given_address_is_dialled_and_the_name_is_not_resolved() {
    let (l, port) = listener();
    let t = builder(&url_of("tcp", "relay.invalid", port), &["127.0.0.1"])
        .build()
        .unwrap();
    assert_eq!(t.peer().to_string(), format!("127.0.0.1:{port}"));
    expect_connection(&l);
}

#[test]
fn the_next_given_address_is_dialled_when_one_refuses() {
    let (_l, port) = listener();
    let t = builder(&url_of("tcp", "relay.invalid", port), &["::1", "127.0.0.1"])
        .build()
        .unwrap();
    assert_eq!(t.peer().to_string(), format!("127.0.0.1:{port}"));
}

#[test]
fn when_every_given_address_fails_the_error_is_the_connects() {
    // The listener holds the port on IPv4, so nothing else takes it on
    // `::1` while the test runs.
    let (_l, port) = listener();
    url_of("tcp", "relay.invalid", port);
    let url = format!("tcp://user:hunter2@relay.invalid:{port}?note=s3cret");
    let e = dial_error(&builder(&url, &["::1"]));
    let text = format!("{e} {e:?}");
    assert!(
        matches!(&e, TcpError::Io(io) if io.kind() == ErrorKind::ConnectionRefused),
        "{text}"
    );
    for hidden in ["hunter2", "s3cret", "resolved"] {
        assert!(!text.contains(hidden), "{text}");
    }
}

/// The host resolves, and to an address that would answer: the dial ends at
/// the list all the same.
#[test]
fn a_host_that_resolves_is_not_dialled_after_the_given_addresses_fail() {
    let (l, port) = listener();
    for host in ["127.0.0.1", "localhost"] {
        let e = dial_error(&builder(&format!("tcp://{host}:{port}"), &["::1"]));
        assert!(
            matches!(&e, TcpError::Io(io) if io.kind() == ErrorKind::ConnectionRefused),
            "{host}: {e:?}"
        );
    }
    assert!(!has_accepted(&l));
}

#[test]
fn the_first_given_address_is_dialled_first() {
    // One port of both loopback addresses, each with a listener.
    let (_v4, _v6, port) = (0..50)
        .find_map(|_| {
            let (v4, port) = listener();
            Some((v4, TcpListener::bind(("::1", port)).ok()?, port))
        })
        .expect("a port free on 127.0.0.1 and on ::1");
    let url = url_of("tcp", "relay.invalid", port);
    for list in [["127.0.0.1", "::1"], ["::1", "127.0.0.1"]] {
        let t = builder(&url, &list).build().unwrap();
        assert_eq!(t.peer().ip(), ip(list[0]), "{list:?}");
    }
}

#[test]
fn an_empty_list_is_refused_before_any_socket() {
    let (l, port) = listener();
    // A loopback host: a list read as "resolve the name" would connect.
    let e = dial_error(&builder(&format!("tcp://127.0.0.1:{port}"), &[]));
    assert!(matches!(&e, TcpError::InvalidConfig(_)), "{e:?}");
    assert!(!has_accepted(&l));
}

/// Without `tls`, `tcps://` is `TlsDisabled` before anything else is read.
const SCHEMES: &[&str] = if cfg!(feature = "tls") {
    &["tcp", "tcps"]
} else {
    &["tcp"]
};

/// Neither setting's refusal hides the other's; with both refused the
/// answer is `end_timeout`'s.
#[test]
fn end_timeout_and_the_given_addresses_are_each_checked_before_any_socket() {
    let (l, port) = listener();
    for scheme in SCHEMES {
        let url = format!("{scheme}://127.0.0.1:{port}");
        for (seconds, addrs, names) in [
            (0, &["127.0.0.1"][..], "end_timeout"),
            (20, &[], "address"),
            (20, &["0.0.0.0"], "0.0.0.0"),
            (0, &["0.0.0.0"], "end_timeout"),
        ] {
            let what = format!("{scheme} {seconds} s {addrs:?}");
            let mut b = builder(&url, addrs);
            b.end_timeout(Duration::from_secs(seconds));
            let e = dial_error(&b);
            assert!(
                matches!(&e, TcpError::InvalidConfig(text) if text.contains(names)),
                "{what}: {e:?}"
            );

            let url = TcpUrl::parse(&url).unwrap();
            let mut config: TcpConfig = url.config.clone();
            config.end_timeout = Some(Duration::from_secs(seconds));
            config.connect_to = Some(addrs.iter().map(|a| ip(a)).collect());
            let e = TcpTransport::connect_with_config(&url, &config)
                .map(drop)
                .expect_err(&what);
            assert!(
                matches!(&e, TcpError::InvalidConfig(text) if text.contains(names)),
                "{what}: {e:?}"
            );
        }
    }
    assert!(!has_accepted(&l));
}

#[test]
fn an_end_timeout_from_the_url_or_the_builder_leaves_the_given_addresses() {
    let (_l, port) = listener();
    let url = url_of("tcp", "relay.invalid", port);
    let from_url = builder(&(url.clone() + "?end_timeout=20"), &["127.0.0.1"]);
    let mut set = builder(&url, &["127.0.0.1"]);
    set.end_timeout(Duration::from_secs(20));
    for b in [from_url, set] {
        let t = b.build().unwrap();
        assert_eq!(t.peer().to_string(), format!("127.0.0.1:{port}"));
    }
}

#[test]
fn an_address_that_names_no_single_host_is_refused_before_any_socket() {
    let (l, port) = listener();
    for scheme in SCHEMES {
        let url = url_of(scheme, "relay.invalid", port);
        for bad in [
            "0.0.0.0",
            "::",
            "::ffff:0.0.0.0",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
            "::ffff:255.255.255.255",
        ] {
            let e = dial_error(&builder(&url, &["127.0.0.1", bad]));
            assert!(
                matches!(&e, TcpError::InvalidConfig(text) if text.contains(bad)),
                "{scheme} {bad}: {e:?}"
            );
        }
    }
    assert!(!has_accepted(&l));
}

/// Why the unspecified address is refused in a list: a system may take it
/// for its own loopback (Linux does), which a URL's host may still name.
#[cfg(target_os = "linux")]
#[test]
fn an_unspecified_url_host_still_reaches_loopback() {
    let (l, port) = listener();
    TcpTransportBuilder::from_url(&format!("tcp://0.0.0.0:{port}"))
        .unwrap()
        .build()
        .unwrap();
    expect_connection(&l);
}

#[test]
fn an_ipv4_mapped_address_is_dialled_over_ipv4() {
    let (_l, port) = listener();
    let t = builder(&url_of("tcp", "relay.invalid", port), &["::ffff:127.0.0.1"])
        .build()
        .unwrap();
    assert_eq!(t.peer().to_string(), format!("127.0.0.1:{port}"));
}

#[test]
fn a_builder_dials_its_list_on_every_build() {
    let (l, port) = listener();
    let b = builder(&url_of("tcp", "relay.invalid", port), &["127.0.0.1"]);
    let _first = b.build().unwrap();
    let _second = b.clone().build().unwrap();
    expect_connection(&l);
    expect_connection(&l);
}

#[test]
fn a_connect_to_key_in_a_url_moves_no_dial() {
    let (_l, port) = listener();
    let url = url_of("tcp", "relay.invalid", port) + "?connect_to=192.0.2.1";
    let t = builder(&url, &["127.0.0.1"]).build().unwrap();
    assert_eq!(t.peer().to_string(), format!("127.0.0.1:{port}"));
}

#[test]
fn a_given_address_is_dialled_in_place_of_another_literal_host() {
    let (_l, port) = listener();
    let t = builder(&format!("tcp://192.0.2.77:{port}"), &["127.0.0.1"])
        .build()
        .unwrap();
    assert_eq!(t.peer().to_string(), format!("127.0.0.1:{port}"));
}

#[cfg(feature = "tls")]
mod tls {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread::JoinHandle;

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tst_core::transport::Transport;

    use super::*;

    /// A rustls server on loopback that holds a certificate for `name`
    /// alone: `TcpListener` does not say which server name it was asked for.
    struct Server {
        port: u16,
        /// The certificate, for `?ca=`.
        ca: PathBuf,
        _dir: tempfile::TempDir,
        /// The server name the client sent, and whether the handshake ended
        /// well.
        seen: JoinHandle<(Option<String>, bool)>,
    }

    fn server_holding_a_certificate_for(name: &str) -> Server {
        let cert = rcgen::generate_simple_self_signed(vec![name.to_string()]).unwrap();
        let pem = cert.cert.pem();
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, &pem).unwrap();
        let certs = vec![CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()];
        let key = cert.signing_key.serialize_pem();
        let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        let (l, port) = listener();
        let seen = std::thread::spawn(move || {
            let (mut sock, _) = l.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut ok = true;
            while ok && conn.is_handshaking() {
                ok = conn.complete_io(&mut sock).is_ok();
            }
            (conn.server_name().map(str::to_string), ok)
        });
        Server {
            port,
            ca,
            _dir: dir,
            seen,
        }
    }

    #[test]
    fn the_server_name_and_the_certificate_check_keep_the_urls_host() {
        let server = server_holding_a_certificate_for("relay.invalid");
        let url = url_of("tcps", "relay.invalid", server.port);
        let mut t = builder(&format!("{url}?ca={}", server.ca.display()), &["127.0.0.1"])
            .build()
            .unwrap();
        assert_eq!(t.peer().to_string(), format!("127.0.0.1:{}", server.port));
        // The client's last handshake message goes out with its first send.
        t.send_bytes(b"ping").unwrap();
        let (name, ok) = server.seen.join().unwrap();
        assert!(ok);
        assert_eq!(name.as_deref(), Some("relay.invalid"));
    }

    #[test]
    fn a_certificate_for_another_name_is_refused() {
        let server = server_holding_a_certificate_for("relay.invalid");
        let url = url_of("tcps", "other.invalid", server.port);
        let e = dial_error(&builder(
            &format!("{url}?ca={}", server.ca.display()),
            &["127.0.0.1"],
        ));
        assert!(matches!(&e, TcpError::Tls(_)), "{e:?}");
        let (name, _) = server.seen.join().unwrap();
        assert_eq!(name.as_deref(), Some("other.invalid"));
    }

    #[test]
    fn a_refused_list_is_refused_before_the_ca_file_is_read() {
        let e = dial_error(&builder(
            "tcps://relay.invalid:9?ca=/nonexistent/ca.pem",
            &["0.0.0.0"],
        ));
        assert!(matches!(&e, TcpError::InvalidConfig(_)), "{e:?}");
    }
}
