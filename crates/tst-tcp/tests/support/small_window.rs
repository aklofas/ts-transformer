//! A listener for peers that read late or slowly, shared by the tst-tcp test
//! binaries that include this file with `#[path]`. It is not a test target of
//! its own (Cargo discovers only `tests/*.rs` and `tests/*/main.rs`).

use std::net::TcpListener;

/// A listener whose connections advertise a 4 KiB window from the
/// handshake on: the buffer is set before `listen`.
pub fn small_window_listener() -> TcpListener {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    s.set_recv_buffer_size(4096)
        .expect("SO_RCVBUF before listen");
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    s.bind(&addr.into()).expect("bind");
    s.listen(1).expect("listen");
    s.into()
}
