//! A raw TCP-interleaved reader, and the server's side of its connection in
//! the kernel's table (`/proc/self/net/tcp`).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use socket2::{Domain, Socket, Type};

use super::raw_rtsp::{in_session, request, scaled, session_id};
use super::wait_for;

pub const ESTABLISHED: u8 = 1;
pub const CLOSE_WAIT: u8 = 8;

/// A connection with a small receive buffer: what its peer sends stays with
/// the peer's kernel.
pub fn connect(port: u16) -> TcpStream {
    connect_from(port, [127, 0, 0, 1], 4096)
}

pub fn connect_from(port: u16, from: [u8; 4], recv_buffer: usize) -> TcpStream {
    connect_over(
        Socket::new(Domain::IPV4, Type::STREAM, None).unwrap(),
        port,
        from,
        recv_buffer,
    )
}

/// [`connect_from`] with a send buffer of `send_buffer` bytes.
pub fn connect_with(port: u16, recv_buffer: usize, send_buffer: usize) -> TcpStream {
    let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
    s.set_send_buffer_size(send_buffer).unwrap();
    connect_over(s, port, [127, 0, 0, 1], recv_buffer)
}

fn connect_over(s: Socket, port: u16, from: [u8; 4], recv_buffer: usize) -> TcpStream {
    s.set_recv_buffer_size(recv_buffer).unwrap();
    s.bind(&SocketAddr::from((from, 0)).into()).unwrap();
    s.connect(&SocketAddr::from(([127, 0, 0, 1], port)).into())
        .unwrap();
    let tcp: TcpStream = s.into();
    tcp.set_read_timeout(Some(scaled(Duration::from_secs(5))))
        .unwrap();
    tcp
}

/// SETUP and PLAY over `s`; the session's id.
pub fn play<S: Read + Write>(s: &mut S, port: u16) -> String {
    let setup = request(
        s,
        &format!(
            "SETUP rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 1\r\n\
             Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n"
        ),
    );
    assert!(setup.contains(" 200 "), "{setup}");
    let sid = session_id(&setup);
    let play = in_session(s, port, "PLAY", "/live", 2, &sid);
    assert!(play.contains(" 200 "), "{play}");
    sid
}

pub fn playing(port: u16) -> TcpStream {
    let mut tcp = connect(port);
    play(&mut tcp, port);
    tcp
}

/// The server's side of `reader`'s connection: its state and the bytes the
/// reader has not acknowledged. `None` once the kernel holds nothing.
pub fn kernel(port: u16, reader: &TcpStream) -> Option<(u8, usize)> {
    kernel_of(port, reader.local_addr().unwrap())
}

pub fn kernel_of(port: u16, reader: SocketAddr) -> Option<(u8, usize)> {
    row(port, reader).map(|(state, _, held)| (state, held))
}

/// The bytes the server's side of `peer`'s connection has received and not
/// read, and those `peer` has not acknowledged.
pub fn queues(port: u16, peer: &TcpStream) -> Option<(usize, usize)> {
    row(port, peer.local_addr().unwrap()).map(|(_, unread, held)| (unread, held))
}

/// State, received and not read, sent and not acknowledged.
fn row(port: u16, reader: SocketAddr) -> Option<(u8, usize, usize)> {
    let SocketAddr::V4(reader) = reader else {
        panic!("{reader} is not IPv4")
    };
    // The port alone would do for one address, not for two. A reset or closed
    // connection may show for a moment as TIME_WAIT or CLOSE, with nothing
    // held.
    tcp_rows(port)
        .into_iter()
        .find(|r| r.peer == reader && !matches!(r.state, 6 | 7))
        .map(|r| (r.state, r.unread, r.held))
}

/// A row of the kernel's table.
pub struct TcpRow {
    pub peer: SocketAddrV4,
    pub state: u8,
    /// Sent and not acknowledged.
    pub held: usize,
    /// Received and not read.
    pub unread: usize,
}

/// The longest [`tcp_rows`] of this process, in microseconds.
static LONGEST_READ: AtomicU64 = AtomicU64::new(0);
/// The most rows one of them found in the table.
static MOST_ROWS: AtomicUsize = AtomicUsize::new(0);

/// The rows whose own port is `port`. The table holds every connection of
/// the network namespace, those in `TIME_WAIT` too: after another process's
/// flood that is a hundred thousand rows and more, so only the rows of `port`
/// are split into fields, found by the place of the port in a row of fixed
/// length (`TMPSZ` in the kernel's `net/ipv4/tcp_ipv4.c`).
pub fn tcp_rows(port: u16) -> Vec<TcpRow> {
    const ROW: usize = 150;
    let began = Instant::now();
    let table = std::fs::read("/proc/self/net/tcp").unwrap();
    let port = format!("{port:04X}");
    let hex = |s: &str| usize::from_str_radix(s, 16).unwrap();
    let ours = |row: &&[u8]| {
        // "   0: 0100007F:1F90 0100007F:C350 01 00000000:00000000 …"
        let colon = row.iter().position(|&b| b == b':');
        colon.is_some_and(|at| row.get(at + 11..at + 15) == Some(port.as_bytes()))
    };
    let rows = table.chunks(ROW).skip(1).filter(ours).map(|row| {
        let f: Vec<&str> = std::str::from_utf8(row)
            .unwrap()
            .split_whitespace()
            .collect();
        let (address, peer_port) = f[2].split_once(':').unwrap();
        let address = u32::from_str_radix(address, 16).unwrap().to_ne_bytes();
        let (held, unread) = f[4].split_once(':').unwrap();
        TcpRow {
            peer: SocketAddrV4::new(address.into(), hex(peer_port) as u16),
            state: hex(f[3]) as u8,
            held: hex(held),
            unread: hex(unread),
        }
    });
    let rows = rows.collect();
    LONGEST_READ.fetch_max(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    MOST_ROWS.fetch_max((table.len() / ROW).saturating_sub(1), Ordering::Relaxed);
    rows
}

/// What the looks at the table have cost, for a failure message.
pub fn table_reads() -> String {
    format!(
        "the longest look at the kernel's table took {:?}, the most rows in it were {}",
        Duration::from_micros(LONGEST_READ.load(Ordering::Relaxed)),
        MOST_ROWS.load(Ordering::Relaxed)
    )
}

#[track_caller]
pub fn until_gone(port: u16, reader: &TcpStream) {
    wait_for(scaled(Duration::from_secs(10)), || {
        kernel(port, reader).is_none().then_some(())
    });
}

/// Everything there is to read, and how it ends.
pub fn read_out(mut s: impl Read) -> (Vec<u8>, Option<ErrorKind>) {
    let (mut all, mut buf) = (Vec::new(), vec![0u8; 64 * 1024]);
    loop {
        match s.read(&mut buf) {
            Ok(0) => return (all, None),
            Ok(n) => all.extend_from_slice(&buf[..n]),
            Err(e) => return (all, Some(e.kind())),
        }
    }
}

/// [`playing`] over `rtsps://`.
#[cfg(feature = "rtsp-server-tls")]
pub fn playing_tls(
    certs: &super::tls_certs::SelfSignedCert,
    port: u16,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut s = rustls::StreamOwned::new(tls_client(certs), connect(port));
    play(&mut s, port);
    s
}

#[cfg(feature = "rtsp-server-tls")]
pub fn tls_client(certs: &super::tls_certs::SelfSignedCert) -> rustls::ClientConnection {
    let roots = tst_core::net::tls::load_root_store(certs.root_pem.as_bytes()).unwrap();
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = "localhost".try_into().unwrap();
    rustls::ClientConnection::new(std::sync::Arc::new(config), name).unwrap()
}
