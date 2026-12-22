//! What a test's TCP listener saw of the dials it stands in for.

use std::io::ErrorKind;
use std::net::TcpListener;

/// Whether a connection waits on `l` now. It takes the connection, and
/// leaves `l` non-blocking.
pub fn has_accepted(l: &TcpListener) -> bool {
    l.set_nonblocking(true).unwrap();
    match l.accept() {
        Ok(_) => true,
        Err(e) if e.kind() == ErrorKind::WouldBlock => false,
        Err(e) => panic!("accept: {e}"),
    }
}
