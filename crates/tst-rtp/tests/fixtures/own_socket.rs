//! The server's own socket of a connection. The server runs in the test's
//! process and does not hand its sockets out, so this one is found among the
//! process's descriptors by its addresses.

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use socket2::SockRef;

use super::raw_rtsp::scaled;
use super::wait_for;

#[cfg(unix)]
type Id = std::os::fd::RawFd;
#[cfg(windows)]
type Id = std::os::windows::io::RawSocket;

/// `f` of the server's side of `client`'s connection, once it is accepted.
pub fn on_servers_side<T>(client: &TcpStream, f: impl FnOnce(SockRef<'_>) -> T) -> T {
    let id = wait_for(scaled(Duration::from_secs(5)), || servers_side(client));
    with(id, f)
}

/// [`on_servers_side`] without a wait: `None` while the server has no such
/// socket.
pub fn on_servers_side_now<T>(client: &TcpStream, f: impl FnOnce(SockRef<'_>) -> T) -> Option<T> {
    servers_side(client).map(|id| with(id, f))
}

fn servers_side(client: &TcpStream) -> Option<Id> {
    // A connection the server has reset has no addresses.
    let (ours, server) = (client.local_addr().ok()?, client.peer_addr().ok()?);
    #[cfg(unix)]
    let mut ids = 3..4096;
    // Handles are multiples of 4.
    #[cfg(windows)]
    let mut ids = (4..65_536).step_by(4);
    ids.find(|&id| with(id, |s| is_between(&s, server, ours)))
}

fn is_between(s: &SockRef<'_>, local: SocketAddr, peer: SocketAddr) -> bool {
    let is =
        |a: std::io::Result<socket2::SockAddr>, b| a.ok().and_then(|a| a.as_socket()) == Some(b);
    is(s.peer_addr(), peer) && is(s.local_addr(), local)
}

/// Calls `f` on a descriptor another part of this process may own.
fn with<T>(id: Id, f: impl FnOnce(SockRef<'_>) -> T) -> T {
    // SAFETY: the descriptor is only asked for addresses and options. Where
    // it is closed or no socket, the calls fail.
    #[cfg(unix)]
    let s = unsafe { std::os::fd::BorrowedFd::borrow_raw(id) };
    // SAFETY: as above.
    #[cfg(windows)]
    let s = unsafe { std::os::windows::io::BorrowedSocket::borrow_raw(id) };
    f(SockRef::from(&s))
}
