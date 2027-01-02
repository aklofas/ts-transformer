// macOS. Two clients connect to an IPv6 listener; the second resets its
// connection while it waits to be accepted.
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

/// Closes `c` with a reset (`SO_LINGER` of zero; `set_linger` is unstable).
fn reset(c: TcpStream) {
    let apple = cfg!(target_vendor = "apple"); // else Linux
    let (sol_socket, so_linger) = if apple { (0xffff, 0x80) } else { (1, 13) };
    let linger = Linger { on: 1, seconds: 0 };
    let r = unsafe { setsockopt(c.as_raw_fd(), sol_socket, so_linger, &linger, 8) };
    assert_eq!(r, 0);
}

fn main() {
    let listener = TcpListener::bind("[::1]:0").unwrap();
    let to = listener.local_addr().unwrap();
    let _first = TcpStream::connect(to).unwrap();
    reset(TcpStream::connect(to).unwrap());
    std::thread::sleep(Duration::from_millis(100));

    // Nothing may run between the two calls: it could overwrite what the
    // first one left on the stack, and the second would return an error.
    let first = listener.accept();
    let second = listener.accept(); // panics
    println!("{first:?}\n{second:?}");
}
