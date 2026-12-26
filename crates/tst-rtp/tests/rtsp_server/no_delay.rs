//! The server sends every frame and every reply at once.

use std::net::TcpStream;
use std::time::Duration;

use tst_rtp::RtspServerBuilder;

use crate::fixtures::own_socket::on_servers_side;
use crate::fixtures::raw_rtsp::scaled;
use crate::fixtures::wait_for;

/// `TCP_NODELAY` is on before the client has sent a byte.
fn sends_without_delay(b: RtspServerBuilder) {
    let server = b.build().unwrap();
    server.start().unwrap();
    let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
    // A search for a socket the server does not have yet may not end on
    // Windows.
    wait_for(scaled(Duration::from_secs(5)), || {
        (server.stats().active_sessions == 1).then_some(())
    });
    wait_for(scaled(Duration::from_secs(5)), || {
        on_servers_side(&client, |s| s.tcp_nodelay().unwrap()).then_some(())
    });
}

#[test]
fn an_accepted_connection_sends_without_delay() {
    sends_without_delay(RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap());
}

#[cfg(feature = "rtsp-server-tls")]
#[test]
fn an_accepted_rtsps_connection_sends_without_delay() {
    let certs = crate::fixtures::tls_certs::SelfSignedCert::generate();
    let mut b = RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap();
    b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
    sends_without_delay(b);
}
