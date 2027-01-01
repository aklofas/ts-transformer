//! std only, for macOS and Linux. Two clients connect to an IPv6 listener;
//! the second resets its connection while it waits to be accepted.
use std::hint::black_box;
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
    let apple = cfg!(target_vendor = "apple");
    let (sol_socket, so_linger) = if apple { (0xffff, 0x80) } else { (1, 13) };
    let linger = Linger { on: 1, seconds: 0 };
    let r = unsafe { setsockopt(c.as_raw_fd(), sol_socket, so_linger, &linger, 8) };
    assert_eq!(r, 0);
}

/// Leaves `byte` on the stack where the next call's frames will be.
#[inline(never)]
fn leave_on_the_stack(byte: u8) {
    black_box([byte; 16384]);
}

fn main() {
    // Optional: 30 is macOS's AF_INET6, 2 is AF_INET.
    let byte: Option<u8> = std::env::args().nth(1).map(|a| a.parse().unwrap());
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let to = listener.local_addr().unwrap();
    let _ordinary = TcpStream::connect(to).unwrap();
    close_with_reset(TcpStream::connect(to).unwrap());
    std::thread::sleep(Duration::from_millis(100));

    let first = listener.accept();
    if let Some(byte) = byte {
        leave_on_the_stack(byte);
    }
    let second = listener.accept();
    println!("ordinary: {first:?}");
    println!("reset: {second:?}");
}
