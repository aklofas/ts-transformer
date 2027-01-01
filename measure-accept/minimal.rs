//! std only. On macOS: a client resets its connection while the connection
//! waits in the queue of an IPv6 listener; `accept` may then panic.
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::time::Duration;

#[repr(C)]
struct Linger {
    on: i32,
    seconds: i32,
}

unsafe extern "C" {
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const Linger, len: u32) -> i32;
}

/// Closing `c` sends a reset.
fn close_with_reset(c: TcpStream) {
    let (sol_socket, so_linger) = if cfg!(target_vendor = "apple") {
        (0xffff, 0x80)
    } else {
        (1, 13) // Linux
    };
    let linger = Linger { on: 1, seconds: 0 };
    let size = size_of::<Linger>() as u32;
    let r = unsafe { setsockopt(c.as_raw_fd(), sol_socket, so_linger, &linger, size) };
    assert_eq!(r, 0);
}

fn main() {
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let to = listener.local_addr().unwrap();
    for round in 0..50 {
        let client = TcpStream::connect(to).unwrap();
        println!("{round}: ordinary: {:?}", listener.accept().map(|(_, a)| a));
        drop(client);

        close_with_reset(TcpStream::connect(to).unwrap());
        std::thread::sleep(Duration::from_millis(20));
        println!("{round}: reset: {:?}", listener.accept().map(|(_, a)| a));
    }
}
