//! What becomes of a connection that has ended while its peer lacks bytes:
//! the server resets it once `undelivered_timeout` has passed since its end,
//! on every way a connection ends, and holds no session for it meanwhile.
//!
//! The tests look at the server's side of the connection in the kernel's
//! table (`/proc/self/net/tcp`). Linux only: elsewhere the server has no
//! count of unacknowledged bytes and closes in order.
#![cfg(target_os = "linux")]

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::ScopedJoinHandle;
use std::time::{Duration, Instant};

use socket2::{Domain, SockRef, Socket, Type};
use tst_core::mpegts::common::Pts90khz;
use tst_rtp::{MountHandle, RtspServer, RtspServerBuilder};

use crate::fixtures::raw_rtsp::{in_session, make_muxer_cfg, request, scaled, session_id};
use crate::fixtures::{push_until_fanout_parks, wait_for};

/// The shortest bound the setting takes.
const BOUND: Duration = Duration::from_secs(1);
/// A bound no test waits for.
const LONG: Duration = Duration::from_secs(60);
/// Longer than `stop()` or `remove_mount()` takes with a reader that does not
/// read, so that a reset at the end itself comes too early.
const PAST_THE_NOTICE: Duration = Duration::from_secs(3);
/// What a loaded machine may add to the bound.
const SLACK: Duration = Duration::from_secs(3);

const ESTABLISHED: u8 = 1;
const CLOSE_WAIT: u8 = 8;

struct Rig {
    server: RtspServer,
    mount: MountHandle,
    port: u16,
}

fn rig(bound: Duration, configure: impl FnOnce(&mut RtspServerBuilder)) -> Rig {
    let mut b = RtspServerBuilder::new("rtsp://127.0.0.1:0").unwrap();
    rig_on(&mut b, bound, configure);
    started(b)
}

fn rig_on(
    b: &mut RtspServerBuilder,
    bound: Duration,
    configure: impl FnOnce(&mut RtspServerBuilder),
) {
    b.undelivered_timeout(bound);
    configure(b);
}

fn started(b: RtspServerBuilder) -> Rig {
    let server = b.build().unwrap();
    let mount = server.add_mount("/live", make_muxer_cfg()).unwrap();
    server.start().unwrap();
    let port = server.local_addr().unwrap().port();
    Rig {
        server,
        mount,
        port,
    }
}

impl Rig {
    fn push(&self, frames: usize) {
        let mut nal = vec![0xBB; 32 * 1024];
        nal[..5].copy_from_slice(&[0, 0, 0, 1, 0x65]);
        for _ in 0..frames {
            // Several frames may share a time stamp: nobody decodes them.
            self.mount
                .push_video(&nal, Pts90khz::new(3600), true)
                .unwrap();
        }
    }

    /// Media until every playing reader's socket is full.
    fn fill(&self) {
        push_until_fanout_parks(&self.server, scaled(Duration::from_secs(30)), || {
            self.push(8);
        });
    }

    fn resets(&self) -> u64 {
        self.server.stats().connections_reset_undelivered
    }

    fn until_reset(&self, n: u64) {
        wait_for(scaled(Duration::from_secs(10)), || {
            (self.resets() == n).then_some(())
        });
    }
}

/// A connection with a small receive buffer: what its peer sends stays with
/// the peer's kernel.
fn connect(port: u16) -> TcpStream {
    connect_from(port, [127, 0, 0, 1], 4096)
}

fn connect_from(port: u16, from: [u8; 4], recv_buffer: usize) -> TcpStream {
    let s = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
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
fn play<S: Read + Write>(s: &mut S, port: u16) -> String {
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

fn playing(port: u16) -> TcpStream {
    let mut tcp = connect(port);
    play(&mut tcp, port);
    tcp
}

/// The server's side of `reader`'s connection: its state and the bytes the
/// reader has not acknowledged. `None` once the kernel holds nothing.
fn kernel(port: u16, reader: &TcpStream) -> Option<(u8, usize)> {
    kernel_of(port, reader.local_addr().unwrap())
}

fn kernel_of(port: u16, reader: SocketAddr) -> Option<(u8, usize)> {
    let SocketAddr::V4(reader) = reader else {
        panic!("{reader} is not IPv4")
    };
    // The port alone would do for one address, not for two.
    let address = u32::from_ne_bytes(reader.ip().octets());
    let reader = format!("{address:08X}:{:04X}", reader.port());
    let hex = |s: &str| usize::from_str_radix(s, 16).unwrap();
    let port_of = |a: &str| hex(a.split(':').nth(1).unwrap());
    let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        let ours = port_of(f[1]) == usize::from(port) && f[2] == reader;
        // A reset or closed connection may show for a moment as TIME_WAIT
        // or CLOSE, with nothing held.
        let (state, held) = (hex(f[3]) as u8, hex(f[4].split(':').next().unwrap()));
        (ours && !matches!(state, 6 | 7)).then_some((state, held))
    })
}

/// The end has begun and the kernel holds bytes for the reader.
fn until_held(port: u16, reader: &TcpStream) {
    wait_for(scaled(Duration::from_secs(10)), || {
        kernel(port, reader)
            .filter(|&(state, held)| state != ESTABLISHED && held > 1)
            .map(drop)
    });
}

/// Wait until the connection is gone; the time since it was last seen with
/// the server's side open, or since `began`. Its end came later than that, so
/// a machine that stalls the test makes this longer and never shorter.
fn gone_after(port: u16, reader: SocketAddr, began: Instant) -> Duration {
    let mut open = began;
    wait_for(scaled(Duration::from_secs(20)), || {
        let now = Instant::now();
        match kernel_of(port, reader) {
            None => return Some(open.elapsed()),
            Some((ESTABLISHED | CLOSE_WAIT, _)) => open = now,
            Some(_) => {}
        }
        None
    })
}

fn until_gone(port: u16, reader: &TcpStream) {
    wait_for(scaled(Duration::from_secs(20)), || {
        kernel(port, reader).is_none().then_some(())
    });
}

/// Everything there is to read, and how it ends.
fn read_out(mut s: impl Read) -> (Vec<u8>, Option<ErrorKind>) {
    let (mut all, mut buf) = (Vec::new(), vec![0u8; 64 * 1024]);
    loop {
        match s.read(&mut buf) {
            Ok(0) => return (all, None),
            Ok(n) => all.extend_from_slice(&buf[..n]),
            Err(e) => return (all, Some(e.kind())),
        }
    }
}

/// One stalled reader's connection, ended by `end`: reset when the bound has
/// passed since its end, and counted once.
fn ends_at_the_bound(
    bound: Duration,
    configure: impl FnOnce(&mut RtspServerBuilder),
    end: impl FnOnce(&Rig),
) {
    let rig = rig(bound, configure);
    let reader = playing(rig.port);
    rig.fill();
    assert_eq!(rig.resets(), 0);
    let began = Instant::now();
    end(&rig);
    let took = gone_after(rig.port, reader.local_addr().unwrap(), began);
    assert!(took >= bound, "gone after {took:?}");
    rig.until_reset(1);
    assert_eq!(read_out(reader).1, Some(ErrorKind::ConnectionReset));
}

/// The reader's place is free at once, its bytes when the bound has passed.
#[test]
fn a_reader_that_stops_reading_and_half_closes_is_reset_at_the_bound() {
    // Longer than `SLACK`, so that twice the bound is too late.
    const BOUND: Duration = Duration::from_secs(4);
    let rig = rig(BOUND, |b| {
        b.max_sessions(1);
    });
    let reader = playing(rig.port);
    rig.fill();
    let began = Instant::now();
    reader.shutdown(Shutdown::Write).unwrap();
    let next = wait_for(scaled(Duration::from_secs(5)), || {
        let mut tcp = connect(rig.port);
        tcp.write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n")
            .ok()?;
        (tcp.read(&mut [0u8; 512]).ok()? > 0).then_some(tcp)
    });
    let held = kernel(rig.port, &reader);
    assert!(
        held.is_some() || began.elapsed() >= BOUND,
        "the place came free only with the socket"
    );
    drop(next);
    until_gone(rig.port, &reader);
    let took = began.elapsed();
    assert!(
        (BOUND..BOUND + SLACK).contains(&took),
        "a bound of {BOUND:?} took {took:?}"
    );
    rig.until_reset(1);
    assert_eq!(read_out(reader).1, Some(ErrorKind::ConnectionReset));
}

/// With room for the reply in the server's send buffer: the reply, the end
/// and the 250 ms of reading on come first.
#[test]
fn a_reader_that_stops_reading_and_tears_down_is_reset_at_the_bound() {
    let rig = rig(BOUND, |_| {});
    let mut reader = connect(rig.port);
    let sid = play(&mut reader, rig.port);
    rig.push(2);
    wait_for(scaled(Duration::from_secs(5)), || {
        kernel(rig.port, &reader).filter(|k| k.1 > 40_000)
    });
    let began = Instant::now();
    let port = rig.port;
    write!(
        reader,
        "TEARDOWN rtsp://127.0.0.1:{port}/live RTSP/1.0\r\nCSeq: 3\r\nSession: {sid}\r\n\r\n"
    )
    .unwrap();
    until_gone(port, &reader);
    assert!(began.elapsed() >= BOUND, "gone after {:?}", began.elapsed());
    rig.until_reset(1);
}

#[test]
fn a_stalled_reader_of_a_removed_mount_is_reset_at_the_bound() {
    ends_at_the_bound(
        PAST_THE_NOTICE,
        |_| {},
        |rig| rig.server.remove_mount("/live").unwrap(),
    );
}

#[test]
fn a_stalled_reader_is_reset_at_the_bound_after_stop() {
    ends_at_the_bound(PAST_THE_NOTICE, |_| {}, |rig| rig.server.stop().unwrap());
}

/// The reader stays silent past the session timeout and its grace, 3 s.
#[test]
fn a_stalled_reader_that_is_reaped_is_reset_at_the_bound() {
    let configure = |b: &mut RtspServerBuilder| {
        b.session_timeout(Duration::from_secs(1));
    };
    ends_at_the_bound(BOUND, configure, |_| {});
}

#[test]
fn a_stalled_reader_is_reset_at_the_bound_after_a_hard_cancel() {
    ends_at_the_bound(BOUND, |_| {}, |rig| rig.server.cancel_handle().cancel());
}

/// The server and its runtime are gone long before the bound; a mount's
/// handle outlives them here.
#[test]
fn a_stalled_reader_of_a_dropped_server_is_reset_at_the_bound() {
    let Rig {
        server,
        mount,
        port,
    } = {
        let rig = rig(BOUND, |_| {});
        let reader = playing(rig.port);
        rig.fill();
        // Checked below through its port: the reader itself stays open.
        std::thread::spawn(move || {
            std::thread::sleep(scaled(Duration::from_secs(30)));
            drop(reader);
        });
        rig
    };
    let peer = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
    let hex_port = format!(":{port:04X}");
    let reader = peer
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f[1].ends_with(&hex_port) && f[3] == "01")
                .then(|| f[2].split(':').nth(1).unwrap().to_owned())
        })
        .next()
        .expect("the reader's connection");
    let reader = u16::from_str_radix(&reader, 16).unwrap();
    let reader = SocketAddr::from(([127, 0, 0, 1], reader));
    let began = Instant::now();
    drop(server);
    wait_for(scaled(Duration::from_secs(20)), || {
        kernel_of(port, reader).is_none().then_some(())
    });
    assert!(began.elapsed() >= BOUND, "gone after {:?}", began.elapsed());
    drop(mount);
}

/// A publisher's connection too: here it never reads the replies.
#[test]
fn a_publisher_that_reads_no_replies_is_reset_at_the_bound() {
    use crate::fixtures::raw_rtsp_publisher::{RawPublisher, SDP_MP2T};
    let rig = rig(BOUND, |_| {});
    let _pub = rig.server.add_publish_mount("/pub").unwrap();
    let mut p = RawPublisher::connect(rig.port);
    assert_eq!(p.announce("/pub", SDP_MP2T), 200);
    assert_eq!(p.setup_interleaved("/pub", "streamid=0").0, 200);
    assert_eq!(p.record("/pub"), 200);
    let mut tcp = p.into_tcp();
    SockRef::from(&tcp).set_recv_buffer_size(4096).unwrap();
    // Until the server's kernel holds replies that stay: the publisher's
    // own kernel takes some first.
    wait_for(scaled(Duration::from_secs(20)), || {
        let ask = "OPTIONS * RTSP/1.0\r\nCSeq: 9\r\n\r\n".repeat(200);
        tcp.write_all(ask.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        kernel(rig.port, &tcp).filter(|k| k.1 > 20_000)
    });
    let began = Instant::now();
    tcp.shutdown(Shutdown::Write).unwrap();
    until_gone(rig.port, &tcp);
    assert!(began.elapsed() >= BOUND, "gone after {:?}", began.elapsed());
    rig.until_reset(1);
}

/// One total from the end: a reader that takes a segment now and then does
/// not start it again.
#[test]
fn a_reader_that_takes_a_little_does_not_prolong_the_bound() {
    // Time for the reader to take some of it on a machine that stalls.
    const BOUND: Duration = Duration::from_secs(4);
    let rig = rig(BOUND, |_| {});
    let mut reader = playing(rig.port);
    rig.fill();
    let before = kernel(rig.port, &reader).unwrap().1;
    let began = Instant::now();
    reader.shutdown(Shutdown::Write).unwrap();
    let mut least = before;
    while let Some((_, held)) = kernel(rig.port, &reader) {
        least = least.min(held);
        let took = began.elapsed();
        assert!(took < BOUND + SLACK, "still held after {took:?}");
        let _ = reader.read(&mut [0u8; 1448]);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(began.elapsed() >= BOUND, "gone after {:?}", began.elapsed());
    assert!(least < before, "the reader took nothing");
    rig.until_reset(1);
}

/// `max_sessions` ended connections are held and a new reader is served.
#[test]
fn held_connections_do_not_take_sessions() {
    let rig = rig(LONG, |b| {
        b.max_sessions(4);
    });
    let readers: Vec<_> = (0..4).map(|_| playing(rig.port)).collect();
    rig.fill();
    for r in &readers {
        r.shutdown(Shutdown::Write).unwrap();
        until_held(rig.port, r);
    }
    wait_for(scaled(Duration::from_secs(5)), || {
        (rig.server.stats().active_sessions == 0).then_some(())
    });
    let _live = playing(rig.port);
    assert_eq!(rig.server.stats().active_sessions, 1);
    for r in &readers {
        assert!(kernel(rig.port, r).is_some_and(|k| k.1 > 1));
    }
    assert_eq!(rig.resets(), 0);
}

/// `stop()` ends as many stalled readers as there are sessions, and there is
/// room for each.
#[test]
fn stop_with_every_place_taken_holds_all_and_cuts_none_early() {
    let rig = rig(LONG, |b| {
        b.max_sessions(4);
    });
    let readers: Vec<_> = (0..4).map(|_| playing(rig.port)).collect();
    rig.fill();
    rig.server.stop().unwrap();
    for r in &readers {
        assert!(kernel(rig.port, r).is_some_and(|k| k.1 > 1));
    }
    assert_eq!(rig.resets(), 0);
}

/// How many ended connections the server's side still keeps.
fn held_count(port: u16) -> usize {
    let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
    let port = format!(":{port:04X}");
    // FIN_WAIT1 and LAST_ACK: this side has ended and the peer lacks bytes.
    let held = |l: &&str| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f[1].ends_with(&port) && matches!(f[3], "04" | "09")
    };
    table.lines().skip(1).filter(held).count()
}

/// Run `f` while media is pushed.
fn with_media<R>(rig: &Rig, f: impl FnOnce() -> R) -> R {
    /// Also when `f` panics, or the scope would wait for ever.
    struct Done<'a>(&'a AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                rig.push(1);
                std::thread::sleep(Duration::from_millis(4));
            }
        });
        let _done = Done(&done);
        f()
    })
}

/// One address that ends stalled connections one after the other never has
/// more held than there may be sessions, and loses only its own.
#[test]
fn one_source_fills_the_cap_with_its_own_connections_only() {
    const CAP: usize = 8;
    const ENDS: u64 = 40;
    let rig = rig(LONG, |b| {
        b.max_sessions(CAP);
    });
    // The oldest of all that is held.
    let others: Vec<_> = (0..2).map(|_| playing(rig.port)).collect();
    rig.fill();
    for r in &others {
        r.shutdown(Shutdown::Write).unwrap();
        until_held(rig.port, r);
    }
    let room = CAP as u64 - 2;
    with_media(&rig, || {
        let mut stalled = Vec::new();
        for n in 1..=ENDS {
            let mut r = connect_from(rig.port, [127, 0, 0, 2], 4096);
            play(&mut r, rig.port);
            wait_for(scaled(Duration::from_secs(10)), || {
                kernel(rig.port, &r).filter(|k| k.1 > 16 * 1024).map(drop)
            });
            r.shutdown(Shutdown::Write).unwrap();
            rig.until_reset(n.saturating_sub(room));
            stalled.push(r);
            wait_for(scaled(Duration::from_secs(5)), || {
                (held_count(rig.port) == (2 + n.min(room)) as usize).then_some(())
            });
        }
    });
    // They are only late: every byte is still there, and a clean end.
    for r in others {
        let left = kernel(rig.port, &r).expect("still held").1;
        let (read, end) = read_out(r);
        assert_eq!(end, None);
        assert!(read.len() >= left - 1, "{} of {left} bytes", read.len());
    }
    assert_eq!(rig.resets(), ENDS - room);
}

/// What a long path does to an end: the reader takes its last bytes a round
/// trip after it.
const ROUND_TRIP: Duration = Duration::from_millis(40);

/// A reader that ends with bytes on the way and then reads them; whether the
/// server's kernel held any at the end, and how the connection ended.
fn ends_a_round_trip_later(mut r: TcpStream, port: u16) -> (bool, Option<ErrorKind>) {
    r.shutdown(Shutdown::Write).unwrap();
    std::thread::sleep(ROUND_TRIP);
    let held = kernel(port, &r).is_some_and(|k| k.1 > 1);
    (held, read_out(&mut r).1)
}

/// As many readers as there are places end at once, each a round trip away
/// from its last bytes.
#[test]
fn readers_on_every_place_that_end_at_once_are_not_reset() {
    const PLACES: usize = 16;
    let rig = rig(LONG, |b| {
        b.max_sessions(PLACES);
    });
    let readers: Vec<_> = (0..PLACES).map(|_| playing(rig.port)).collect();
    rig.fill();
    let ends: Vec<_> = std::thread::scope(|s| {
        let port = rig.port;
        let all: Vec<_> = readers
            .into_iter()
            .map(|r| s.spawn(move || ends_a_round_trip_later(r, port)))
            .collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert_eq!(ends, vec![(true, None); PLACES]);
    assert_eq!(rig.resets(), 0);
}

/// Every place is taken again as soon as a reader a round trip away can take
/// it, while the last one's bytes are on the way.
#[test]
fn readers_that_join_and_leave_on_every_place_are_not_reset() {
    const PLACES: usize = 8;
    const ROUNDS: usize = 12;
    let rig = rig(LONG, |b| {
        // One more: the server frees a place a moment after its reader's end.
        b.max_sessions(PLACES + 1);
    });
    let port = rig.port;
    // One joins at a time, and only while there is room: a session that ends
    // late is waited for, or the server would refuse the next reader.
    let door = Mutex::new(());
    let join_in = &|| {
        let _alone = door.lock().unwrap();
        wait_for(scaled(Duration::from_secs(10)), || {
            (rig.server.stats().active_sessions <= PLACES).then_some(())
        });
        let mut r = connect_from(port, [127, 0, 0, 1], 16 * 1024);
        play(&mut r, port);
        r
    };
    let ends: Vec<(bool, Option<ErrorKind>)> = with_media(&rig, || {
        std::thread::scope(|s| {
            let join = |t: ScopedJoinHandle<_>| t.join().unwrap();
            let place = move || {
                let mut ends = Vec::new();
                let mut last = None;
                for _ in 0..ROUNDS {
                    // The connection, SETUP and PLAY take a round trip each.
                    std::thread::sleep(3 * ROUND_TRIP);
                    let r = join_in();
                    std::thread::sleep(ROUND_TRIP);
                    // A round trip is over long before four more are; a
                    // machine that stalls a thread must not change that.
                    ends.extend(last.map(join));
                    last = Some(s.spawn(move || ends_a_round_trip_later(r, port)));
                }
                ends.extend(last.map(join));
                ends
            };
            let places: Vec<_> = (0..PLACES).map(|_| s.spawn(place)).collect();
            places.into_iter().flat_map(|p| p.join().unwrap()).collect()
        })
    });
    assert_eq!(ends.len(), PLACES * ROUNDS);
    let resets = rig.resets();
    assert!(
        ends.iter().all(|e| e.1.is_none()),
        "{resets} reset by the server; {ends:?}"
    );
    let held = ends.iter().filter(|e| e.0).count();
    assert!(
        held > ends.len() / 2,
        "only {held} ended with bytes on the way"
    );
    assert_eq!(rig.resets(), 0);
}

#[test]
fn stop_does_not_wait_for_the_bound() {
    let rig = rig(LONG, |_| {});
    let reader = playing(rig.port);
    rig.fill();
    let began = Instant::now();
    rig.server.stop().unwrap();
    assert!(
        began.elapsed() < scaled(Duration::from_secs(10)),
        "stop() took {:?}",
        began.elapsed()
    );
    assert!(kernel(rig.port, &reader).is_some_and(|k| k.1 > 1));
}

/// The bound cuts nobody who is only late: the media, the notice and the end
/// arrive whole.
#[test]
fn a_reader_that_catches_up_after_stop_reads_everything_and_a_clean_end() {
    let rig = rig(LONG, |_| {});
    let reader = playing(rig.port);
    rig.push(8);
    wait_for(scaled(Duration::from_secs(5)), || {
        kernel(rig.port, &reader).filter(|k| k.1 > 200_000)
    });
    let sent = rig.server.stats().total_rtp_bytes_sent;
    rig.server.stop().unwrap();
    until_held(rig.port, &reader);
    let (read, end) = read_out(&reader);
    assert_eq!(end, None, "after {} bytes", read.len());
    assert!(read.len() as u64 > sent, "{} of {sent} read", read.len());
    let last = String::from_utf8_lossy(&read[read.len() - 400..]).into_owned();
    assert!(last.contains("Notice: 5402"), "{last}");
    assert_eq!(rig.resets(), 0);
}

/// A player that is killed resets its connection: while it was live, or
/// after its half-close.
#[test]
fn a_reader_that_resets_is_not_a_cut() {
    let rig = rig(LONG, |_| {});
    let kill = |r: TcpStream| {
        let peer = r.local_addr().unwrap();
        SockRef::from(&r).set_linger(Some(Duration::ZERO)).unwrap();
        drop(r);
        wait_for(scaled(Duration::from_secs(5)), || {
            kernel_of(rig.port, peer).is_none().then_some(())
        });
    };
    let live = playing(rig.port);
    rig.fill();
    kill(live);
    wait_for(scaled(Duration::from_secs(5)), || {
        (rig.server.stats().active_sessions == 0).then_some(())
    });
    let ended = playing(rig.port);
    rig.fill();
    ended.shutdown(Shutdown::Write).unwrap();
    until_held(rig.port, &ended);
    kill(ended);
    assert_eq!(rig.resets(), 0);
}

/// A connection that cannot be held is reset at its end, so a peer that uses
/// up the descriptors gains nothing. In a process of its own: the limit is
/// the process's.
#[test]
fn without_a_free_descriptor_a_connection_is_reset_at_once_and_counted() {
    const CHILD: &str = "TST_ENDED_NO_DESCRIPTOR";
    const NAME: &str = "ended::without_a_free_descriptor_a_connection_is_reset_at_once_and_counted";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let rig = rig(LONG, |_| {});
    let reader = playing(rig.port);
    rig.fill();
    let mut before = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `before` is a writable rlimit for the duration of the call.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) },
        0
    );
    let limit = |rlim_cur| {
        let l = libc::rlimit { rlim_cur, ..before };
        // SAFETY: `l` is a valid rlimit for the duration of the call.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) }, 0);
    };
    // Below every descriptor that is open: no new one can be made.
    limit(3);
    reader.shutdown(Shutdown::Write).unwrap();
    rig.until_reset(1);
    // A leak checker opens files at the exit.
    limit(before.rlim_cur);
    assert_eq!(read_out(reader).1, Some(ErrorKind::ConnectionReset));
}

#[cfg(feature = "rtsp-server-tls")]
mod tls {
    use super::*;
    use crate::fixtures::tls_certs::SelfSignedCert;
    use std::sync::Arc;

    type Reader = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

    fn tls_rig(certs: &SelfSignedCert, configure: impl FnOnce(&mut RtspServerBuilder)) -> Rig {
        let mut b = RtspServerBuilder::new("rtsps://127.0.0.1:0").unwrap();
        b.tls_cert(certs.cert_path.clone(), certs.key_path.clone());
        rig_on(&mut b, PAST_THE_NOTICE, configure);
        started(b)
    }

    fn reader(certs: &SelfSignedCert, port: u16) -> Reader {
        let roots = tst_core::net::tls::load_root_store(certs.root_pem.as_bytes()).unwrap();
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = "localhost".try_into().unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
        let mut s = rustls::StreamOwned::new(conn, connect(port));
        play(&mut s, port);
        s
    }

    fn ends(end: impl FnOnce(&Rig, &TcpStream)) {
        let certs = SelfSignedCert::generate();
        let rig = tls_rig(&certs, |_| {});
        let r = reader(&certs, rig.port);
        rig.fill();
        let began = Instant::now();
        end(&rig, &r.sock);
        let took = gone_after(rig.port, r.sock.local_addr().unwrap(), began);
        assert!(took >= PAST_THE_NOTICE, "gone after {took:?}");
        rig.until_reset(1);
        assert_eq!(read_out(&r.sock).1, Some(ErrorKind::ConnectionReset));
    }

    #[test]
    fn an_rtsps_reader_that_half_closes_is_reset_at_the_bound() {
        ends(|_, tcp| tcp.shutdown(Shutdown::Write).unwrap());
    }

    #[test]
    fn a_stalled_rtsps_reader_is_reset_at_the_bound_after_stop() {
        ends(|rig, _| rig.server.stop().unwrap());
    }

    /// Nothing was sent to a peer that never spoke: nothing is held and
    /// nothing counted.
    #[test]
    fn a_tls_handshake_that_times_out_leaves_nothing_held() {
        let certs = SelfSignedCert::generate();
        let rig = tls_rig(&certs, |b| {
            b.tls_handshake_timeout(Duration::from_millis(200));
        });
        let silent = connect(rig.port);
        assert_eq!(read_out(&silent).1, None);
        // Ended in order, with nothing for the peer but the end.
        assert!(kernel(rig.port, &silent).is_none_or(|k| k.1 <= 1));
        assert_eq!(rig.resets(), 0);
    }
}
