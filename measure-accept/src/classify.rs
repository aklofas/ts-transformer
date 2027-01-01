//! The two accept loops' classifiers, copied word for word.

use std::io;

/// `crates/tst-rtp/src/rtsp/server/listener.rs`, lines 336 to 344.
/// False: the loop asks for no connection for 100 ms.
pub fn lost_its_connection(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    matches!(
        e.kind(),
        ConnectionAborted | ConnectionRefused | ConnectionReset
    )
}

/// `crates/tst-hls/src/http_server.rs`, lines 626 to 647.
/// False: the loop waits 50 ms, doubling to 1 s.
pub fn one_connection_failed(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    // The rest of the network errors accept(2) lists for TCP, which have
    // no kind of their own.
    #[cfg(target_os = "linux")]
    if matches!(
        e.raw_os_error(),
        Some(libc::EPROTO | libc::ENOPROTOOPT | libc::EHOSTDOWN | libc::ENONET | libc::EOPNOTSUPP)
    ) {
        return true;
    }
    matches!(
        e.kind(),
        ConnectionAborted
            | ConnectionReset
            | ConnectionRefused
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
            | Interrupted
    )
}
