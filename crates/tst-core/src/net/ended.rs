//! Connections that have ended while their peer lacks bytes: held until the
//! peer has everything, and reset when it takes too long.
//!
//! A closed socket's undelivered bytes stay with the kernel for minutes, or
//! for as long as the peer takes a few of them now and then. Whoever ends a
//! connection hands its socket to [`EndedConnections::hold`] instead; one
//! thread of the process looks at every socket held. It is a thread and not
//! a task because a server's runtime may end before its connections do.

use std::collections::HashMap;
use std::io::Read;
use std::net::{Shutdown, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use socket2::{SockRef, Socket};

use super::Source;

/// Whether this system counts unacknowledged bytes. Where it does not, an
/// ended connection closes in order and is left to the kernel.
const COUNTS: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// How often the thread looks at the sockets it holds.
const LOOK_EVERY: Duration = Duration::from_millis(50);

/// The most that is read, and discarded, of what a held connection's peer
/// still sends.
const DISCARD_CAP: usize = 1024 * 1024;

/// Up to this cap a hand-over at the cap asks every held socket whether it
/// is done: two system calls each, on a server's thread and under the locks.
/// Above it nothing is asked: the thread let go of every socket that was
/// done at its last look, so what is held had something left about
/// `LOOK_EVERY` ago.
const ASKED_AT_THE_CAP: usize = 256;

/// Why an ended connection was not followed to its end. A cause can be
/// added, so a match outside this crate needs a wildcard arm:
///
/// ```compile_fail,E0004
/// use tst_core::net::ended::CutCause;
/// fn name(cause: CutCause) -> &'static str {
///     match cause {
///         CutCause::Bound => "bound",
///         CutCause::Cap => "cap",
///         CutCause::NotHeld => "not held",
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CutCause {
    /// The peer had not acknowledged everything at the bound.
    Bound,
    /// As many are held as may be, and another took its place.
    Cap,
    /// The socket could not be held: no descriptor or no thread was free.
    NotHeld,
}

/// An ended connection that was cut while its peer lacked bytes. A field
/// can be added, so only this crate builds one:
///
/// ```compile_fail,E0639
/// use tst_core::net::ended::{Cut, CutCause};
/// let _ = Cut {
///     peer: "192.0.2.1:9".parse().unwrap(),
///     undelivered: 0,
///     cause: CutCause::Bound,
///     reset: true,
/// };
/// ```
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Cut {
    pub peer: SocketAddr,
    /// The bytes the peer had not acknowledged.
    pub undelivered: u64,
    pub cause: CutCause,
    /// Whether the connection was reset. `false`: the system refused, and the
    /// close is in order.
    pub reset: bool,
}

/// The ended connections of one server: their bound, their count of resets.
/// It outlives the server for as long as a connection is held.
#[derive(Clone)]
pub struct EndedConnections(Arc<Group>);

struct Group {
    bound: Duration,
    cap: usize,
    resets: AtomicU64,
    /// Told of every cut, on the thread that made it.
    report: fn(&Cut),
    owners: &'static Owners,
}

impl EndedConnections {
    /// At most `cap` sockets are held. For one more, those that need no
    /// more waiting are let go; if that makes no room, the oldest of the
    /// [`Source`] that holds the most is reset. With a `cap` above 256 those
    /// that need no more waiting go at the thread's next look instead, so in
    /// the 50 ms before it another can be reset in the place of one.
    ///
    /// A connection counts from its end, also while its last bytes are only
    /// on their way. The client's limit gives such a one a moment first,
    /// because there it is the newcomer that is reset, whoever it is. Here
    /// the newcomer is always held and a source that floods loses its own
    /// sockets, while a moment outside the cap would let one source hold
    /// descriptors without limit.
    pub fn new(bound: Duration, cap: usize, report: fn(&Cut)) -> Self {
        Self::owned_by(&OWNERS, bound, cap, report)
    }

    fn owned_by(owners: &'static Owners, bound: Duration, cap: usize, report: fn(&Cut)) -> Self {
        Self(Arc::new(Group {
            bound,
            cap,
            resets: AtomicU64::new(0),
            report,
            owners,
        }))
    }

    /// The connections reset so far because their peer had not acknowledged
    /// everything.
    pub fn resets(&self) -> u64 {
        self.0.resets.load(Ordering::Relaxed)
    }

    /// Take over an ended connection; the caller drops its socket after
    /// this. The write side is shut. A connection whose peer has everything,
    /// or that is gone, needs nothing more. Another is held through a second
    /// descriptor, and one that cannot be held is reset by the caller's
    /// drop. Does nothing where the system gives no count.
    pub fn hold(&self, socket: SockRef<'_>, peer: SocketAddr) {
        if !COUNTS {
            return;
        }
        let _ = socket.shutdown(Shutdown::Write);
        let Some(undelivered) = undelivered(&socket) else {
            return;
        };
        let copy = socket.try_clone().map(|copy| Held {
            // A read that would block would stop the looks at the others.
            discard: if copy.set_nonblocking(true).is_ok() {
                DISCARD_CAP
            } else {
                0
            },
            socket: copy,
            peer,
            until: Instant::now() + self.0.bound,
            group: Arc::clone(&self.0),
        });
        let cut = match copy.map(|h| self.0.owners.add(h)) {
            Ok(Ok(made_room)) => made_room,
            _ => Some(self.0.cut(&socket, peer, undelivered, CutCause::NotHeld)),
        };
        if let Some(cut) = cut {
            self.0.report(&cut);
        }
    }
}

impl Group {
    /// Have the last close of `socket` reset the connection.
    fn cut(&self, socket: &Socket, peer: SocketAddr, undelivered: usize, cause: CutCause) -> Cut {
        let reset = socket.set_linger(Some(Duration::ZERO)).is_ok();
        if reset {
            self.resets.fetch_add(1, Ordering::Relaxed);
        }
        Cut {
            peer,
            undelivered: undelivered as u64,
            cause,
            reset,
        }
    }

    /// A log subscriber that panics must not end the thread that holds the
    /// other sockets, nor unwind out of a connection's drop.
    fn report(&self, cut: &Cut) {
        let _ = std::panic::catch_unwind(|| (self.report)(cut));
    }
}

// How often this thread has asked a socket.
#[cfg(test)]
thread_local!(static ASKED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// What the peer of a connection with its write side shut has not
/// acknowledged; `None` when nothing is left to wait for. The state is asked
/// first: after a reset the count keeps the bytes the kernel threw away.
fn undelivered(socket: &Socket) -> Option<usize> {
    #[cfg(test)]
    ASKED.with(|n| n.set(n.get() + 1));
    #[cfg(unix)]
    let s = std::os::fd::AsFd::as_fd(socket);
    #[cfg(windows)]
    let s = std::os::windows::io::AsSocket::as_socket(socket);
    if super::connection_gone(s) {
        return None;
    }
    // The bytes written are not needed where `COUNTS` is true.
    lacking(super::unacknowledged_bytes(s, 0)?)
}

/// `count` without this side's own end, which the kernel counts too; `None`
/// when that is all.
fn lacking(count: usize) -> Option<usize> {
    let own_end = usize::from(super::all_acknowledged(1, true));
    (!super::all_acknowledged(count, true)).then(|| count - own_end)
}

struct Held {
    socket: Socket,
    peer: SocketAddr,
    until: Instant,
    /// What may still be read and discarded.
    discard: usize,
    group: Arc<Group>,
}

impl Held {
    /// Whether the socket is to be held on. A cut goes to `cuts`.
    fn look(&mut self, now: Instant, buf: &mut [u8], cuts: &mut Vec<(Arc<Group>, Cut)>) -> bool {
        let Some(undelivered) = undelivered(&self.socket) else {
            return false;
        };
        if now >= self.until {
            let cut = self
                .group
                .cut(&self.socket, self.peer, undelivered, CutCause::Bound);
            cuts.push((Arc::clone(&self.group), cut));
            return false;
        }
        while self.discard > 0 {
            let most = buf.len().min(self.discard);
            match self.socket.read(&mut buf[..most]) {
                Ok(n) if n > 0 => self.discard -= n,
                _ => break,
            }
        }
        true
    }
}

/// Make room in `list` for one more socket of `group`.
fn make_room(list: &mut Vec<Held>, group: &Arc<Group>) -> Option<Cut> {
    let own = |h: &Held| Arc::ptr_eq(&h.group, group);
    if list.iter().filter(|h| own(h)).count() < group.cap {
        return None;
    }
    if group.cap <= ASKED_AT_THE_CAP {
        list.retain(|h| !own(h) || undelivered(&h.socket).is_some());
    }
    let mut places = HashMap::new();
    for h in list.iter().filter(|h| own(h)) {
        *places.entry(Source::of(h.peer.ip())).or_insert(0) += 1;
    }
    if places.values().sum::<usize>() < group.cap {
        return None;
    }
    let most = places.values().max()?;
    let oldest = |h: &Held| own(h) && places.get(&Source::of(h.peer.ip())) == Some(most);
    let h = list.remove(list.iter().position(oldest)?);
    // Its peer may have caught up in the meantime.
    let undelivered = undelivered(&h.socket)?;
    Some(group.cut(&h.socket, h.peer, undelivered, CutCause::Cap))
}

/// One thread and the sockets it holds.
struct Owner {
    /// The process it runs in: a forked child has a copy of this value and
    /// of the sockets, but no thread.
    pid: u32,
    /// Oldest first; `None` once the thread has left.
    held: Mutex<Option<Vec<Held>>>,
}

impl Owner {
    /// Look at every socket after each `wait` until none is left.
    fn run(&self, mut wait: impl FnMut(Duration)) {
        let mut buf = [0u8; 16 * 1024];
        loop {
            wait(LOOK_EVERY);
            let mut cuts = Vec::new();
            let mut list = lock(&self.held);
            let now = Instant::now();
            if let Some(held) = list.as_mut() {
                held.retain_mut(|h| h.look(now, &mut buf, &mut cuts));
            }
            if list.as_ref().is_none_or(Vec::is_empty) {
                *list = None;
            }
            let left = list.is_none();
            // Not under the lock: a subscriber may be slow, and a server's
            // thread waits for the lock when it hands a socket over.
            drop(list);
            for (group, cut) in &cuts {
                group.report(cut);
            }
            if left {
                return;
            }
        }
    }
}

/// The process's owner, started by the first socket and again after it has
/// left.
struct Owners {
    current: Mutex<Option<Arc<Owner>>>,
    pid: fn() -> u32,
    spawn: fn(Arc<Owner>) -> std::io::Result<()>,
}

static OWNERS: Owners = Owners {
    current: Mutex::new(None),
    pid: std::process::id,
    spawn: spawn_owner,
};

fn spawn_owner(owner: Arc<Owner>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("tst-ended".into())
        .spawn(move || owner.run(std::thread::sleep))
        .map(drop)
}

impl Owners {
    /// Have a thread hold the socket; what was cut to make room for it. `Err`
    /// when no thread could be started.
    fn add(&self, held: Held) -> std::io::Result<Option<Cut>> {
        let mut current = lock(&self.current);
        let pid = (self.pid)();
        if let Some(owner) = current.as_ref().filter(|o| o.pid == pid)
            && let Some(list) = lock(&owner.held).as_mut()
        {
            let cut = make_room(list, &held.group);
            list.push(held);
            return Ok(cut);
        }
        let owner = Arc::new(Owner {
            pid,
            held: Mutex::new(Some(vec![held])),
        });
        (self.spawn)(Arc::clone(&owner))?;
        *current = Some(owner);
        Ok(None)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
mod tests {
    use super::*;
    use crate::net::tests::{eventually, unread_connection};
    use std::io::{ErrorKind, Write};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicU32, AtomicUsize};

    const BOUND: Duration = Duration::from_millis(400);
    /// A bound no test waits for.
    const LONG: Duration = Duration::from_secs(60);

    /// The cuts of every test; a test finds its own by the peer's address.
    static CUTS: Mutex<Vec<Cut>> = Mutex::new(Vec::new());

    fn record(cut: &Cut) {
        lock(&CUTS).push(*cut);
    }

    fn cuts_of(peer: SocketAddr) -> Vec<(CutCause, bool)> {
        let cuts = lock(&CUTS);
        let own = cuts.iter().filter(|c| c.peer == peer);
        own.inspect(|c| assert!(c.undelivered > 0, "{c:?}"))
            .map(|c| (c.cause, c.reset))
            .collect()
    }

    /// An owner no other test hands a socket to.
    fn owners(pid: fn() -> u32, spawn: fn(Arc<Owner>) -> std::io::Result<()>) -> &'static Owners {
        // Listed, so that a leak checker still reaches it.
        static ALL: Mutex<Vec<&'static Owners>> = Mutex::new(Vec::new());
        let owners: &'static Owners = Box::leak(Box::new(Owners {
            current: Mutex::new(None),
            pid,
            spawn,
        }));
        lock(&ALL).push(owners);
        owners
    }

    fn held(owners: &Owners) -> usize {
        let current = lock(&owners.current);
        let owner = current.as_ref();
        owner.map_or(0, |o| lock(&o.held).as_ref().map_or(0, Vec::len))
    }

    /// End a connection whose peer has read nothing; the peer, its address
    /// and the bytes it has to read.
    fn end(ended: &EndedConnections) -> (TcpStream, SocketAddr, usize) {
        let (tx, rx, written) = unread_connection();
        let peer = tx.peer_addr().unwrap();
        ended.hold(SockRef::from(&tx), peer);
        (rx, peer, written)
    }

    /// What the peer reads, and how its connection ends.
    fn read_to_end(rx: &mut TcpStream) -> (usize, std::io::Result<()>) {
        rx.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let (mut read, mut buf) = (0, vec![0u8; 64 * 1024]);
        loop {
            match rx.read(&mut buf) {
                Ok(0) => return (read, Ok(())),
                Ok(n) => read += n,
                Err(e) => return (read, Err(e)),
            }
        }
    }

    fn was_reset(end: std::io::Result<()>) -> bool {
        end.is_err_and(|e| e.kind() == ErrorKind::ConnectionReset)
    }

    #[test]
    fn a_held_socket_is_reset_at_the_bound_loopback() {
        let ended = EndedConnections::new(BOUND, 8, record);
        let began = Instant::now();
        let (mut rx, peer, written) = end(&ended);
        eventually("the reset", || ended.resets() == 1);
        assert!(
            began.elapsed() >= BOUND,
            "reset after {:?}",
            began.elapsed()
        );
        let (read, end) = read_to_end(&mut rx);
        assert!(read < written && was_reset(end), "{read} of {written} read");
        eventually("the report", || !cuts_of(peer).is_empty());
        assert_eq!(cuts_of(peer), [(CutCause::Bound, true)]);
    }

    /// Both edges, asked at given times instead of waited for. The thread
    /// looks every `LOOK_EVERY`, so a socket goes at most that long after
    /// the bound.
    #[test]
    fn a_look_cuts_at_the_bound_and_not_before() {
        let owners = blind();
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (tx, _rx, _) = unread_connection();
        let peer = tx.peer_addr().unwrap();
        let before = Instant::now();
        ended.hold(SockRef::from(&tx), peer);
        let after = Instant::now();

        let owner = lock(&owners.current).clone().unwrap();
        let mut list = lock(&owner.held);
        let held = &mut list.as_mut().unwrap()[0];
        let mut look = |now| {
            let mut cuts = Vec::new();
            let kept = held.look(now, &mut [0; 64], &mut cuts);
            (kept, cuts.len())
        };
        assert_eq!(look(before + LONG - Duration::from_millis(1)), (true, 0));
        assert_eq!(look(after + LONG), (false, 1));
        assert_eq!(ended.resets(), 1);
    }

    /// One look after every 50 ms, however long a socket has been held: a
    /// peer that has everything frees its place within that.
    #[test]
    fn the_owner_looks_once_every_50_ms() {
        let owners = blind();
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (tx, rx, _) = unread_connection();
        ended.hold(SockRef::from(&tx), tx.peer_addr().unwrap());
        let owner = lock(&owners.current).clone().unwrap();

        let (mut waits, mut rx) = (Vec::new(), Some(rx));
        owner.run(|wait| {
            waits.push(wait);
            // The peer is gone before the fourth look, which is the last.
            if waits.len() == 4
                && let Some(rx) = rx.take()
            {
                SockRef::from(&rx).set_linger(Some(Duration::ZERO)).unwrap();
                drop(rx);
                eventually("the reset", || undelivered(&SockRef::from(&tx)).is_none());
            }
        });
        assert_eq!(waits, [Duration::from_millis(50); 4]);
    }

    /// Its thread ends with the last socket; the next one starts another.
    #[test]
    fn the_owner_ends_when_it_holds_nothing_and_starts_again() {
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        static ENDED: AtomicUsize = AtomicUsize::new(0);
        fn counted(owner: Arc<Owner>) -> std::io::Result<()> {
            STARTED.fetch_add(1, Ordering::SeqCst);
            std::thread::Builder::new()
                .spawn(move || {
                    owner.run(std::thread::sleep);
                    ENDED.fetch_add(1, Ordering::SeqCst);
                })
                .map(drop)
        }
        let owners = owners(std::process::id, counted);
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        for round in 1..=2 {
            let (mut a, ..) = end(&ended);
            let (mut b, ..) = end(&ended);
            assert_eq!(STARTED.load(Ordering::SeqCst), round, "one thread for both");
            assert!(read_to_end(&mut a).1.is_ok());
            eventually("the first let go", || held(owners) == 1);
            assert_eq!(ENDED.load(Ordering::SeqCst), round - 1);
            assert!(read_to_end(&mut b).1.is_ok());
            eventually("the thread's end", || ENDED.load(Ordering::SeqCst) == round);
        }
    }

    /// What the peer still sends is read, or the kernel would reset the
    /// connection for it at once, but not without end.
    #[test]
    fn the_owner_stops_reading_after_one_mebibyte() {
        let owners = owners(std::process::id, spawn_owner);
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (tx, mut rx, _) = unread_connection();
        // Fixed, so what is sent and not read by the owner is little.
        SockRef::from(&tx).set_recv_buffer_size(64 * 1024).unwrap();
        SockRef::from(&rx).set_send_buffer_size(64 * 1024).unwrap();
        ended.hold(SockRef::from(&tx), tx.peer_addr().unwrap());
        drop(tx);
        rx.set_nonblocking(true).unwrap();
        let (mut sent, mut moved) = (0, Instant::now());
        while moved.elapsed() < Duration::from_secs(1) && sent < 4 * DISCARD_CAP {
            match rx.write(&[0u8; 4096]) {
                Ok(n) => (sent, moved) = (sent + n, Instant::now()),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("after {sent} bytes: {e}"),
            }
        }
        assert!(
            (DISCARD_CAP..DISCARD_CAP + 512 * 1024).contains(&sent),
            "the peer could send {sent} bytes"
        );
        assert_eq!((held(owners), ended.resets()), (1, 0));
    }

    #[test]
    fn a_socket_whose_peer_catches_up_closes_in_order() {
        let owners = owners(std::process::id, spawn_owner);
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (mut rx, peer, written) = end(&ended);
        assert_eq!(held(owners), 1);
        let (read, end) = read_to_end(&mut rx);
        assert!(end.is_ok(), "{end:?}");
        assert_eq!(read, written);
        eventually("the socket let go", || held(owners) == 0);
        assert_eq!((ended.resets(), cuts_of(peer)), (0, vec![]));
    }

    #[test]
    fn a_held_socket_whose_peer_resets_leaves_the_owner() {
        let owners = owners(std::process::id, spawn_owner);
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (rx, peer, _) = end(&ended);
        assert_eq!(held(owners), 1);
        SockRef::from(&rx).set_linger(Some(Duration::ZERO)).unwrap();
        drop(rx);
        eventually("the socket let go", || held(owners) == 0);
        assert_eq!((ended.resets(), cuts_of(peer)), (0, vec![]));
    }

    /// A connection its peer has reset before its end is not held at all.
    #[test]
    fn a_connection_that_is_gone_at_its_end_is_not_held() {
        let owners = owners(std::process::id, |_| panic!("nothing to hold"));
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (tx, rx, _) = unread_connection();
        let peer = tx.peer_addr().unwrap();
        SockRef::from(&rx).set_linger(Some(Duration::ZERO)).unwrap();
        drop(rx);
        eventually("the reset", || undelivered(&SockRef::from(&tx)).is_none());
        ended.hold(SockRef::from(&tx), peer);
        assert_eq!((ended.resets(), cuts_of(peer)), (0, vec![]));
    }

    #[test]
    fn an_owner_that_cannot_start_resets_at_once_and_counts() {
        let owners = owners(std::process::id, |_| Err(ErrorKind::WouldBlock.into()));
        let ended = EndedConnections::owned_by(owners, LONG, 8, record);
        let (mut rx, peer, _) = end(&ended);
        assert_eq!(ended.resets(), 1);
        assert_eq!(cuts_of(peer), [(CutCause::NotHeld, true)]);
        assert!(was_reset(read_to_end(&mut rx).1));
    }

    /// A forked child has the owner's value but not its thread.
    #[test]
    fn an_owner_of_another_process_id_is_started_afresh() {
        static PID: AtomicU32 = AtomicU32::new(1);
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let owners = owners(
            || PID.load(Ordering::SeqCst),
            |owner| {
                STARTED.fetch_add(1, Ordering::SeqCst);
                spawn_owner(owner)
            },
        );
        let ended = EndedConnections::owned_by(owners, BOUND, 8, record);
        let (_a, ..) = end(&ended);
        PID.store(2, Ordering::SeqCst);
        let (_b, ..) = end(&ended);
        assert_eq!(STARTED.load(Ordering::SeqCst), 2);
        eventually("both reset", || ended.resets() == 2);
    }

    /// A subscriber that panics on the warning does not end the thread.
    #[test]
    fn a_report_that_panics_leaves_the_other_sockets_held() {
        let owners = owners(std::process::id, spawn_owner);
        let panics = EndedConnections::owned_by(owners, BOUND, 8, |_| panic!("on purpose"));
        let other = EndedConnections::owned_by(owners, 2 * BOUND, 8, record);
        let (_a, ..) = end(&panics);
        let (_b, ..) = end(&other);
        eventually("the first reset", || panics.resets() == 1);
        eventually("the other's reset", || other.resets() == 1);
    }

    /// A peer that has every byte and not yet the end lacks nothing.
    #[test]
    fn the_own_end_is_not_an_undelivered_byte() {
        assert_eq!([0, 1, 2, 11].map(lacking), [None, None, Some(1), Some(10)]);
    }

    /// An owner whose thread never looks, so that only a hand-over changes
    /// what is held.
    fn blind() -> &'static Owners {
        owners(std::process::id, |_| Ok(()))
    }

    /// End a stalled connection that is said to come from `peer`.
    fn end_from(ended: &EndedConnections, peer: &str) -> (TcpStream, SocketAddr) {
        let peer = peer.parse().unwrap();
        let (tx, rx, _) = unread_connection();
        ended.hold(SockRef::from(&tx), peer);
        (rx, peer)
    }

    #[test]
    fn at_the_cap_the_oldest_of_the_fullest_source_goes() {
        let owners = blind();
        let other = EndedConnections::owned_by(owners, LONG, 4, record);
        let ended = EndedConnections::owned_by(owners, LONG, 4, record);
        let mut open: Vec<_> = (1..=3)
            .map(|port| end_from(&other, &format!("192.0.2.2:{port}")))
            .collect();
        // The IPv4-mapped address is the second one's: two of one source.
        let peers = [
            "192.0.2.1:11",
            "192.0.2.2:12",
            "[::ffff:192.0.2.2]:13",
            "[2001:db8::1]:14",
        ];
        open.extend(peers.map(|p| end_from(&ended, p)));
        assert_eq!(
            (held(owners), ended.resets()),
            (7, 0),
            "the cap is not passed"
        );

        open.push(end_from(&ended, "192.0.2.3:15"));
        let cut = |peer: &str| cuts_of(peer.parse().unwrap());
        assert_eq!(cut("192.0.2.2:12"), [(CutCause::Cap, true)]);
        assert_eq!((held(owners), ended.resets()), (7, 1));
        assert!(was_reset(read_to_end(&mut open[4].0).1));

        // Four sources with one each: the oldest of all.
        open.push(end_from(&ended, "192.0.2.4:16"));
        assert_eq!(cut("192.0.2.1:11"), [(CutCause::Cap, true)]);
        assert_eq!((held(owners), ended.resets()), (7, 2));

        // Two addresses of one /64.
        open.push(end_from(&ended, "[2001:db8::2]:17"));
        assert_eq!(cut("[::ffff:192.0.2.2]:13"), [(CutCause::Cap, true)]);
        open.push(end_from(&ended, "192.0.2.5:18"));
        assert_eq!(cut("[2001:db8::1]:14"), [(CutCause::Cap, true)]);

        assert_eq!((other.resets(), ended.resets()), (0, 4));
        assert_eq!(held(owners), 7);
    }

    /// The tests that open hundreds of sockets take turns, and close what a
    /// blind owner would keep: a process may have 1024 descriptors only.
    static MANY_SOCKETS: Mutex<()> = Mutex::new(());

    fn close_all(owners: &Owners) {
        *lock(&owners.current) = None;
    }

    /// With 256 places every held socket is asked whether it is done, with
    /// 257 none is: a hand-over runs on a thread of the server and under the
    /// locks. The one handed over and the one that goes are asked in both.
    #[test]
    fn a_hand_over_asks_every_held_socket_up_to_a_cap_of_256() {
        let _alone = lock(&MANY_SOCKETS);
        for (cap, expected) in [(256, 256 + 2), (257, 2)] {
            let owners = blind();
            let ended = EndedConnections::owned_by(owners, LONG, cap, record);
            let end = || {
                let (tx, rx) = brief_unread_connection();
                let before = ASKED.with(|n| n.get());
                ended.hold(SockRef::from(&tx), tx.peer_addr().unwrap());
                (rx, ASKED.with(|n| n.get()) - before)
            };
            let _held: Vec<_> = (0..cap).map(|_| end()).collect();
            assert_eq!((held(owners), ended.resets()), (cap, 0));
            let (_rx, asked) = end();
            assert_eq!((held(owners), ended.resets()), (cap, 1));
            assert_eq!(asked, expected, "a cap of {cap}");
            close_all(owners);
        }
    }

    /// Above 256 places a socket that is done keeps its place until the
    /// thread's next look, so another may be reset that the exact rule would
    /// have spared. The cap still holds, the newcomer is still held, and one
    /// that is done is never reset or counted, also when it is the one to go.
    #[test]
    fn above_a_cap_of_256_a_done_socket_makes_room_at_the_next_look() {
        const CAP: usize = 257;
        let _alone = lock(&MANY_SOCKETS);
        let owners = blind();
        let ended = EndedConnections::owned_by(owners, LONG, CAP, record);
        let end = |source: &str, port: usize| {
            let (tx, rx) = brief_unread_connection();
            let peer = format!("{source}:{port}").parse().unwrap();
            ended.hold(SockRef::from(&tx), peer);
            (tx, rx, peer)
        };
        let end_stalled = |source, port| {
            let (_, rx, peer) = end(source, port);
            (rx, peer)
        };
        let catch_up = |(tx, rx, _): &mut (TcpStream, TcpStream, SocketAddr)| {
            assert!(read_to_end(rx).1.is_ok());
            eventually("the last byte", || {
                undelivered(&SockRef::from(&*tx)).is_none()
            });
        };
        // The oldest of the fullest source, and one of another source.
        let mut oldest = end("192.0.2.11", 1);
        let next: Vec<_> = (2..CAP)
            .map(|port| end_stalled("192.0.2.11", port))
            .collect();
        let mut other = end("192.0.2.12", 1);
        assert_eq!((held(owners), ended.resets()), (CAP, 0));
        catch_up(&mut oldest);
        catch_up(&mut other);

        let _a = end("192.0.2.13", 1);
        assert_eq!(
            (held(owners), ended.resets()),
            (CAP, 0),
            "the oldest was done"
        );
        let _b = end("192.0.2.13", 2);
        assert_eq!((held(owners), ended.resets()), (CAP, 1));
        assert_eq!(cuts_of(next[0].1), [(CutCause::Cap, true)]);

        let owner = lock(&owners.current).clone().unwrap();
        let (now, mut cuts) = (Instant::now(), Vec::new());
        let mut list = lock(&owner.held);
        let list_held = list.as_mut().unwrap();
        list_held.retain_mut(|h| h.look(now, &mut [0; 64], &mut cuts));
        drop(list);
        assert_eq!(
            (held(owners), cuts.len()),
            (CAP - 1, 0),
            "the other was done"
        );
        let _c = end("192.0.2.13", 3);
        assert_eq!((held(owners), ended.resets()), (CAP, 1));
        assert_eq!((cuts_of(oldest.2), cuts_of(other.2)), (vec![], vec![]));
        close_all(owners);
    }

    /// As `unread_connection`, with a small send buffer that is full at once.
    fn brief_unread_connection() -> (TcpStream, TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        SockRef::from(&listener).set_recv_buffer_size(4096).unwrap();
        let mut tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        SockRef::from(&tx).set_send_buffer_size(16 * 1024).unwrap();
        let (rx, _) = listener.accept().unwrap();
        tx.set_nonblocking(true).unwrap();
        while tx.write(&[0u8; 4096]).is_ok() {}
        (tx, rx)
    }

    /// A socket with nothing left to deliver, or whose peer is gone, makes
    /// the room before one that is still waited for.
    #[test]
    fn at_the_cap_sockets_that_are_done_make_room_first() {
        let owners = blind();
        let ended = EndedConnections::owned_by(owners, LONG, 3, record);
        let (_stalled, ..) = end(&ended);
        let (tx, mut rx, _) = unread_connection();
        ended.hold(SockRef::from(&tx), tx.peer_addr().unwrap());
        assert!(read_to_end(&mut rx).1.is_ok());
        eventually("the last byte", || {
            undelivered(&SockRef::from(&tx)).is_none()
        });
        let (gone, rx, _) = unread_connection();
        ended.hold(SockRef::from(&gone), gone.peer_addr().unwrap());
        SockRef::from(&rx).set_linger(Some(Duration::ZERO)).unwrap();
        drop(rx);
        eventually("the reset", || undelivered(&SockRef::from(&gone)).is_none());
        assert_eq!(held(owners), 3, "nobody looked");

        let (_a, ..) = end(&ended);
        assert_eq!((held(owners), ended.resets()), (2, 0));
        let (_b, ..) = end(&ended);
        assert_eq!((held(owners), ended.resets()), (3, 0));
    }
}
