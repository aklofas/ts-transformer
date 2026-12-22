//! What a test's TCP listener saw of the dials it stands in for.

use std::io::ErrorKind;
use std::net::TcpListener;
use std::time::{Duration, Instant};

use crate::timing::scaled;

/// Whether a connection waits on `l` now: for a test that expects none. It
/// takes the connection, and leaves `l` non-blocking.
pub fn has_accepted(l: &TcpListener) -> bool {
    l.set_nonblocking(true).unwrap();
    match l.accept() {
        Ok(_) => true,
        Err(e) if e.kind() == ErrorKind::WouldBlock => false,
        Err(e) => panic!("accept: {e}"),
    }
}

/// Take the connection a client made to `l`, waiting up to 10 s (scaled) for
/// it: a client's connect can return before the listener's queue shows the
/// connection. Leaves `l` non-blocking.
///
/// # Panics
///
/// When none arrives in that time.
#[track_caller]
pub fn expect_connection(l: &TcpListener) {
    let deadline = Instant::now() + scaled(Duration::from_secs(10));
    while !has_accepted(l) {
        assert!(Instant::now() < deadline, "no connection arrived");
        std::thread::sleep(Duration::from_millis(1));
    }
}
