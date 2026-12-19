//! Per-stream-ID rules a listener consults during each SRT handshake.
//!
//! Every [`SrtListener`](crate::SrtListener) installs libsrt's listen
//! callback before it starts listening. The callback asks the listener's
//! [`ListenDecider`], if it has one, then looks the caller's stream ID up in
//! the listener's [`ListenRules`], and accepts, accepts with a passphrase, or
//! rejects with a reason the caller reads. A listener with no decider, the
//! default [`default_rule`](crate::SrtListenerConfig::default_rule) and a
//! table that was never edited accepts every caller, as libsrt does by
//! default.
//! Wherever a passphrase applies (a listener-wide one or an `AcceptWith`
//! rule) a handshake-v4 caller is refused with
//! [`RejectReason::VersionUnsupported`]; see [`ListenRule::AcceptWith`].
//!
//! Stability: Provisional.

use crate::error::{OptionError, RejectReason, last_error};
use crate::options::Passphrase;
use crate::socket::set_passphrase;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_int, c_void};
use std::net::SocketAddr;
use std::panic::{RefUnwindSafe, UnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

/// The lowest reject code an application may set (`SRT_REJC_PREDEFINED`);
/// libsrt reserves everything below for itself.
const FIRST_APPLICATION_REASON: i32 = 1000;
const MAX_APPLICATION_REASON: i32 = i32::MAX - 1000;

/// What the listener does with a caller whose stream ID matched a rule, or
/// with any other caller when this is the default rule.
#[non_exhaustive]
#[derive(Clone, Debug)]
pub enum ListenRule {
    /// Accept with the listener's own settings (libsrt's default behavior).
    Accept,
    /// Accept, with this passphrase applied to the connection. libsrt then
    /// rejects a caller whose key material does not match with
    /// [`RejectReason::BadSecret`]. The key length is negotiated from the
    /// caller's key material (libsrt HSv5), so a rule cannot set it; the
    /// listener-wide `SrtListenerBuilder::key_length` is a preference: a
    /// caller that leaves its length unset adopts it, and libsrt's
    /// negotiation also makes an explicit receiver-role caller adopt it.
    /// Only a caller with the sender role keeps its own length.
    ///
    /// Every handshake-v4 caller (libsrt before 1.3.0) is refused wherever a
    /// passphrase applies, including a legacy encoder that holds the right
    /// passphrase and would have keyed after connecting: HSv4 keying happens
    /// after the connection, libsrt admits a v4 caller that never keys, and
    /// the hook cannot tell them apart. The listener refuses it with
    /// [`RejectReason::VersionUnsupported`] internally; no reject code
    /// reaches a v4 caller, which sees the connection closed.
    AcceptWith {
        /// The passphrase the connection must use.
        passphrase: Passphrase,
    },
    /// Refuse during the handshake; the caller reads `reason`. Only
    /// predefined (`1000..=1999`) or user-defined (`2000..`) reasons are
    /// allowed, up to `i32::MAX - 1000` (libsrt adds 1000 on the wire).
    Reject(RejectReason),
}

/// What a [`ListenDecider`] is shown of one handshake. Every value comes
/// from the caller and nothing in it is verified.
///
/// `Debug` prints the stream ID's length, never its bytes.
pub struct Handshake<'a> {
    stream_id: &'a [u8],
    peer_addr: SocketAddr,
    handshake_version: u32,
}

impl Handshake<'_> {
    /// The caller's stream ID as libsrt hands it over: untrusted bytes, up
    /// to 512 of them, cut at the first NUL, empty when the caller sent none
    /// (a handshake-v4 caller always), and not necessarily UTF-8.
    pub fn stream_id(&self) -> &[u8] {
        self.stream_id
    }

    /// The handshake's source address. libsrt's handshake cookie carries no
    /// secret, so the address proves nothing about who sent it.
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    /// The caller's SRT handshake version: 5, or 4 for a caller on libsrt
    /// before 1.3.0.
    pub fn handshake_version(&self) -> u32 {
        self.handshake_version
    }
}

impl std::fmt::Debug for Handshake<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handshake")
            .field("stream_id_len", &self.stream_id.len())
            .field("peer_addr", &self.peer_addr)
            .field("handshake_version", &self.handshake_version)
            .finish()
    }
}

type DeciderFn = dyn Fn(&Handshake<'_>) -> Option<ListenRule> + Send + Sync + 'static;

/// A closure a listener asks at every handshake, before its
/// [`ListenRules`]. Set it with
/// [`SrtListenerBuilder::decider`](crate::SrtListenerBuilder::decider) or in
/// [`SrtListenerConfig::decider`](crate::SrtListenerConfig::decider).
///
/// It is shown the caller's [`Handshake`] and answers `Some(rule)` to decide
/// the caller itself, or `None` to leave the caller to the listen rules as
/// they stand. Their default is the config's
/// [`default_rule`](crate::SrtListenerConfig::default_rule),
/// [`ListenRule::Accept`] unless set: a decider that must fail closed
/// answers `Some` for every caller, or the listener is built with a default
/// rule of `Reject`.
///
/// ```no_run
/// use tst_srt::error::RejectReason;
/// use tst_srt::{ListenRule, SrtListenerBuilder};
///
/// # fn main() -> Result<(), tst_srt::BindError> {
/// let mut builder = SrtListenerBuilder::new();
/// builder.decider(|hs| match hs.stream_id() {
///     b"publish:amber" | b"publish:cobalt" => Some(ListenRule::Accept),
///     _ => Some(ListenRule::Reject(RejectReason::NotFound)),
/// });
/// let listener = builder.bind("127.0.0.1:9000")?;
/// # drop(listener);
/// # Ok(())
/// # }
/// ```
///
/// # Where it runs, and what it must not do
///
/// The decider runs inside the handshake, on libsrt's receive thread for the
/// listener's UDP port. For its whole duration the listener and every
/// connection accepted from it stand still: nothing on that port is read or
/// acknowledged, so their receivers deliver only what they had already
/// buffered, and later handshakes wait. On loopback at the
/// default 120 ms latency, a 200 ms decision delayed an established
/// connection's deliveries by up to 210 ms, and a 2 s one made its sender
/// drop 99 messages as too late. So it must not block or wait on I/O;
/// answer from state already in memory. A blocking call on that port (a
/// `recv` on a connection accepted from it, a `send` whose buffer is full,
/// a connect to it) ends at its own timeout, or never without one unless
/// another thread closes that socket: what it waits for is read by the
/// thread it holds. Editing the listen
/// rules from inside it, its own listener's included, is fine: no tst-srt
/// lock is held while it runs. Process exit waits for a decision in
/// progress, as a close of the listener from another thread does. Never end
/// the process from inside a decider: the exit closes the listener on the
/// decider's own thread, which then waits for itself, and the process
/// hangs.
///
/// A decider may close, cancel or drop any SRT socket, its own listener and
/// the connections accepted from its port included. The call returns at
/// once and another thread makes the close. A close of the listener itself
/// completes only after the decider has returned; a close on its port that
/// waits for unsent data waits until then, or until its linger ends; any
/// other close takes effect right away, while the decider still runs. So never wait inside a decider
/// for a close to take effect; a pipeline shell's `close()` is such a wait
/// when a send on it is parked on another thread. From the moment a decider
/// closes its listener, the listener refuses every caller with
/// [`RejectReason::Fallback`], the one being decided included unless its
/// rule rejects it. Each close made inside a decider runs on a thread of
/// its own for as long as the close takes, up to the socket's linger when
/// the peer leaves data unacknowledged. If that thread cannot be started, a
/// warning is logged and the socket stays open until the process exits.
///
/// [`accept`](crate::SrtListener::accept),
/// [`accept_timeout`](crate::SrtListener::accept_timeout) and a bind
/// ([`SrtListenerBuilder::bind`](crate::SrtListenerBuilder::bind),
/// [`SrtListener::bind_with`](crate::SrtListener::bind_with)) called inside
/// a decider, on any listener and for any address, are refused at once
/// with [`AcceptError::Other`](crate::AcceptError::Other) or
/// [`BindError::Other`](crate::BindError::Other).
///
/// A decision of 50 ms or more logs a warning with its duration. A caller
/// whose connect timeout (3 s by default) passes during a decision has given
/// up; if the answer admits it anyway, `accept` still hands out its dead
/// socket.
///
/// # What each answer does
///
/// - The listener's own rules still apply: a handshake-v4 caller is refused
///   wherever a passphrase applies, whichever answer chose the rule (see
///   [`ListenRule::AcceptWith`]), and `accept` still closes a socket whose
///   stream ID differs from the one the decider was shown.
/// - A panic, or a [`ListenRule::Reject`] code libsrt cannot send (below
///   1000 or above `i32::MAX - 1000`), refuses the caller with
///   [`RejectReason::Fallback`]; the same closure is asked at the next
///   handshake. An unsendable code also logs a warning: at most one warning
///   per 10 s per listener, of either kind, and none prints the stream ID.
/// - A caller whose source address is neither IPv4 nor IPv6 is refused with
///   `Fallback` without asking the closure.
/// - A refused caller is decided again for each copy of its handshake libsrt
///   still holds: a 2 s rejecting decision ran three times for one caller,
///   6 s in all.
///
/// # Lifetime
///
/// The decider is in place before the listener listens, so no handshake is
/// decided without it, and it is fixed for the listener's life. To change
/// how callers are decided while the listener runs, let the closure read
/// state it shares with your code, or answer `None` and edit the listen
/// rules, which stay editable through
/// [`SrtListener::rules`](crate::SrtListener::rules).
///
/// The listener lets go of the closure when it closes, on the closing
/// thread; if a decision is running then, the last reference goes when it
/// ends, on libsrt's thread. Once process exit has started it is never
/// dropped. A clone (of a `ListenDecider`, or of a config holding one) given
/// to several listeners is one closure, asked on each port's receive thread,
/// possibly at the same time, with its state shared between them.
#[derive(Clone)]
pub struct ListenDecider {
    f: Arc<DeciderFn>,
}

impl ListenDecider {
    /// Wrap `f`; see the type's documentation for what it may do.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&Handshake<'_>) -> Option<ListenRule> + Send + Sync + 'static,
    {
        Self { f: Arc::new(f) }
    }
}

impl std::fmt::Debug for ListenDecider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenDecider").finish_non_exhaustive()
    }
}

// Declared so `SrtListenerConfig` and `SrtListenerBuilder` keep both auto
// traits. Sound in the marker's sense: the hook answers a panicking closure
// with a refusal and asks the same closure again, so a caller that wants
// no shared state seen after a panic must build its closure that way.
impl UnwindSafe for ListenDecider {}
impl RefUnwindSafe for ListenDecider {}

thread_local! {
    /// Set on a thread for as long as a listener's decider runs on it. A
    /// `const` `Cell<bool>` has no destructor, so a closer may read it on a
    /// thread that is ending.
    static IN_DECIDER: Cell<bool> = const { Cell::new(false) };
}

/// Whether the calling thread is inside a listener's decider. That thread
/// is libsrt's receive thread for the listener's port: a close of a socket
/// on the port must not run on it, and an `accept` there could not return.
pub(crate) fn in_decider() -> bool {
    IN_DECIDER.get()
}

/// Marks the calling thread as inside a decider until dropped, also on
/// unwind.
struct DeciderMarker {
    was: bool,
}

impl DeciderMarker {
    fn set() -> Self {
        Self {
            was: IN_DECIDER.replace(true),
        }
    }
}

impl Drop for DeciderMarker {
    fn drop(&mut self) {
        IN_DECIDER.set(self.was);
    }
}

/// Run `f` as a decider's thread runs its decider. For the closer's tests.
#[cfg(test)]
pub(crate) fn inside_a_decider<R>(f: impl FnOnce() -> R) -> R {
    let _marker = DeciderMarker::set();
    f()
}

/// Why a [`ListenRules`] edit was refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ListenRuleError {
    /// A [`ListenRule::Reject`] with a reason below 1000: those codes belong
    /// to libsrt.
    #[error("reject reason {0:?} is reserved for libsrt (codes below 1000)")]
    InternalReason(RejectReason),
    /// A [`ListenRule::Reject`] whose code libsrt cannot send: it adds 1000
    /// on the wire, so codes above `i32::MAX - 1000` overflow.
    #[error("reject reason {0:?} is out of range (codes above 2147482647)")]
    ReasonOutOfRange(RejectReason),
    /// The stream ID key holds a NUL byte; libsrt hands the listen hook a C
    /// string, so such a key could never match.
    #[error("stream ID key contains a NUL byte")]
    InteriorNul,
    /// The listener this table belongs to is closed.
    #[error("listener is closed")]
    Closed,
}

/// Handle to one listener's rules, from
/// [`SrtListener::rules`](crate::SrtListener::rules).
///
/// A clone is the same table. Usable from any thread, including while
/// another thread is parked in `accept()` (obtain it before the accept loop
/// starts, as with `cancel_handle()`). An edit takes effect for the next
/// handshake. Once the listener is closed, `set` and `set_default` return
/// [`ListenRuleError::Closed`] and `remove` returns `false`; `clear` still
/// succeeds on the dead table and `len` stays readable.
///
/// Matching is exact on the stream ID. A caller with no stream ID, an empty
/// one, or one that is not UTF-8 gets the default rule.
/// A key holding a NUL byte is refused ([`ListenRuleError::InteriorNul`]),
/// because libsrt hands the listen hook the stream ID as a C string. A caller
/// whose stream ID holds a NUL is matched up to the NUL by libsrt, and
/// `accept` closes its socket.
#[derive(Clone)]
pub struct ListenRules {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    table: RwLock<Table>,
    closed: AtomicBool,
    /// The listener itself carries a passphrase (builder, URL or config field).
    listener_passphrase: bool,
    /// The stream ID the hook matched for each socket it accepted, newest
    /// last; `accept` checks the socket against it.
    admitted: Mutex<VecDeque<(srt_sys::SRTSOCKET, Box<[u8]>)>>,
    /// Filled only by `install`, emptied only by `uninstall`. Its lock is
    /// held only to clone the decider out, never while the decider runs.
    decider: Mutex<Option<ListenDecider>>,
    /// When the last warning about a decision was logged.
    last_warning: Mutex<Option<Instant>>,
}

/// A decision at least this long logs a warning: the whole port stands
/// still for its length, and 50 ms is under half the default latency.
const SLOW_DECISION: Duration = Duration::from_millis(50);
/// At most one warning about a decision per listener in this window.
const WARNING_WINDOW: Duration = Duration::from_secs(10);

/// Records kept per listener. A handshake that later fails never reaches
/// `accept`, so its record only leaves by eviction; an evicted socket that
/// does reach `accept` is closed. Eviction costs availability (a legitimate
/// caller is closed and must reconnect), never admission.
const ADMITTED_CAP: usize = 1024;

pub(crate) struct Table {
    rules: HashMap<String, ListenRule>,
    default: ListenRule,
}

impl std::fmt::Debug for ListenRules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let decider = self.inner.decider().is_some();
        let t = self.inner.read();
        let default = match &t.default {
            ListenRule::Accept => "Accept",
            ListenRule::AcceptWith { .. } => "AcceptWith",
            ListenRule::Reject(_) => "Reject",
        };
        f.debug_struct("ListenRules")
            .field("rules", &t.rules.len())
            .field("default", &default)
            .field("closed", &self.inner.closed.load(Ordering::Acquire))
            .field("decider", &decider)
            .finish()
    }
}

impl Inner {
    fn new(listener_passphrase: bool, decider: Option<ListenDecider>, default: ListenRule) -> Self {
        Self {
            table: RwLock::new(Table {
                rules: HashMap::new(),
                default,
            }),
            closed: AtomicBool::new(false),
            listener_passphrase,
            admitted: Mutex::new(VecDeque::new()),
            decider: Mutex::new(decider),
            last_warning: Mutex::new(None),
        }
    }

    // Poison is recovered: every critical section is one clone or take.
    fn decider(&self) -> std::sync::MutexGuard<'_, Option<ListenDecider>> {
        self.decider.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Log a decision that took `took` (and, with `unsendable`, answered a
    /// reject code libsrt cannot send), at most once per `WARNING_WINDOW`.
    /// Never given the stream ID.
    fn warn_decision(&self, now: Instant, took: Duration, unsendable: bool) {
        if took < SLOW_DECISION && !unsendable {
            return;
        }
        {
            let mut last = self.last_warning.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| now.saturating_duration_since(t) < WARNING_WINDOW) {
                return;
            }
            *last = Some(now);
        }
        let duration_ms = took.as_millis() as u64;
        if unsendable {
            tracing::warn!(
                duration_ms,
                "SRT listener: a decider answered a reject code libsrt cannot send; the caller was refused with Fallback"
            );
        } else {
            tracing::warn!(
                duration_ms,
                "SRT listener: a decider took {duration_ms} ms; every connection on the listener's port stood still meanwhile"
            );
        }
    }

    // Poison is recovered: every critical section is a single deque operation.
    fn admitted(&self) -> std::sync::MutexGuard<'_, VecDeque<(srt_sys::SRTSOCKET, Box<[u8]>)>> {
        self.admitted.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn record_admitted(&self, ns: srt_sys::SRTSOCKET, stream_id: &[u8]) {
        let mut q = self.admitted();
        if q.len() == ADMITTED_CAP {
            q.pop_front();
        }
        q.push_back((ns, stream_id.into()));
    }

    fn take_admitted(&self, ns: srt_sys::SRTSOCKET) -> Option<Box<[u8]>> {
        let mut q = self.admitted();
        // Newest first, should libsrt ever reuse a socket ID.
        let i = q.iter().rposition(|(s, _)| *s == ns)?;
        q.remove(i).map(|(_, id)| id)
    }

    // Poison is recovered: every write is a single map operation or
    // assignment, so a panic cannot leave the table torn.
    fn read(&self) -> RwLockReadGuard<'_, Table> {
        self.table.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Table> {
        self.table.write().unwrap_or_else(|e| e.into_inner())
    }

    fn check_open(&self) -> Result<(), ListenRuleError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ListenRuleError::Closed);
        }
        Ok(())
    }
}

pub(crate) fn validate(rule: &ListenRule) -> Result<(), ListenRuleError> {
    match rule {
        ListenRule::Reject(r) if r.raw() < FIRST_APPLICATION_REASON => {
            Err(ListenRuleError::InternalReason(*r))
        }
        ListenRule::Reject(r) if r.raw() > MAX_APPLICATION_REASON => {
            Err(ListenRuleError::ReasonOutOfRange(*r))
        }
        _ => Ok(()),
    }
}

impl ListenRules {
    /// Set the rule for callers whose stream ID is exactly `stream_id`,
    /// replacing any rule already there. A rule for the empty string is
    /// stored but never matches: an empty stream ID gets the default.
    ///
    /// # Errors
    ///
    /// [`ListenRuleError::InternalReason`] or
    /// [`ListenRuleError::ReasonOutOfRange`] for a `Reject` code libsrt
    /// cannot send, [`ListenRuleError::InteriorNul`] for a key holding a NUL
    /// byte, and [`ListenRuleError::Closed`] once the listener is closed.
    pub fn set(&self, stream_id: &str, rule: ListenRule) -> Result<(), ListenRuleError> {
        if stream_id.contains('\0') {
            return Err(ListenRuleError::InteriorNul);
        }
        validate(&rule)?;
        self.inner.check_open()?;
        self.inner.write().rules.insert(stream_id.to_owned(), rule);
        Ok(())
    }

    /// Remove the rule for `stream_id`. Returns `false` when there was none
    /// or the listener is closed (a key with a NUL byte is never present).
    pub fn remove(&self, stream_id: &str) -> bool {
        if stream_id.contains('\0') || self.inner.check_open().is_err() {
            return false;
        }
        self.inner.write().rules.remove(stream_id).is_some()
    }

    /// Set the rule for callers no explicit rule matches. It starts as the
    /// listener config's
    /// [`default_rule`](crate::SrtListenerConfig::default_rule),
    /// [`ListenRule::Accept`] unless set.
    pub fn set_default(&self, rule: ListenRule) -> Result<(), ListenRuleError> {
        validate(&rule)?;
        self.inner.check_open()?;
        self.inner.write().default = rule;
        Ok(())
    }

    /// Remove every explicit rule. The default rule stays. Succeeds on a
    /// closed table too, where it only empties the dead table.
    pub fn clear(&self) {
        self.inner.write().rules.clear();
    }

    /// The number of explicit rules (the default is not counted).
    pub fn len(&self) -> usize {
        self.inner.read().rules.len()
    }

    /// Whether there are no explicit rules.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A table bound to no socket.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            inner: Arc::new(Inner::new(false, None, ListenRule::Accept)),
        }
    }
}

/// The table of every open listener, keyed by its listening socket. The
/// hook's opaque pointer carries the `SRTSOCKET`, never an `Arc`: libsrt can
/// still run the hook for an in-flight handshake while the listener closes
/// on another thread, and a missing entry then refuses the caller.
static REGISTRY: LazyLock<Mutex<HashMap<srt_sys::SRTSOCKET, Arc<Inner>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Poison is recovered: every critical section is a single map operation.
fn registry() -> std::sync::MutexGuard<'static, HashMap<srt_sys::SRTSOCKET, Arc<Inner>>> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Insert the registry entry for `lsn` and install the trampoline. Called by
/// `SrtListener::bind_with` after `srt_bind`, before `srt_listen`.
///
/// `decider` and `default` are in place before the hook is, so no
/// handshake is decided without them.
pub(crate) fn install(
    lsn: srt_sys::SRTSOCKET,
    listener_passphrase: bool,
    decider: Option<ListenDecider>,
    default: ListenRule,
) -> Result<ListenRules, OptionError> {
    let inner = Arc::new(Inner::new(listener_passphrase, decider, default));
    registry().insert(lsn, inner.clone());
    // SAFETY: `lsn` is a live socket the caller owns; `listen_hook` matches
    // `srt_listen_callback_fn` and the opaque value is a plain integer.
    let rc = unsafe {
        srt_sys::srt_listen_callback(lsn, Some(listen_hook), lsn as usize as *mut c_void)
    };
    if rc < 0 {
        let err = last_error().into();
        registry().remove(&lsn);
        return Err(err);
    }
    Ok(ListenRules { inner })
}

/// Remove the entry (if any) and flip `closed`. Called before every
/// `srt_close` in `exit_guard`. No-op for sockets that are not listeners.
///
/// Never logs: the exit handler's drain calls this after glibc destroyed the
/// exiting thread's thread-locals.
pub(crate) fn uninstall(handle: srt_sys::SRTSOCKET) {
    let removed = registry().remove(&handle);
    if let Some(inner) = removed {
        inner.closed.store(true, Ordering::Release);
        // Dropped after both locks: its `Drop` is the caller's code, which
        // the exit handler never runs. A panic of that code stops here, as
        // it does in the hook: the `srt_close` that follows this call still
        // has to run.
        let decider = inner.decider().take();
        if crate::exit_guard::is_exiting() {
            std::mem::forget(decider);
        } else if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(decider)))
        {
            drop_payload(payload);
        }
    }
}

/// Remove and return the stream ID the listen hook matched when it accepted
/// `ns` on the listener `lsn`. `None` when the hook never accepted it, its
/// record was evicted, or the listener is closing.
pub(crate) fn take_admitted(lsn: srt_sys::SRTSOCKET, ns: srt_sys::SRTSOCKET) -> Option<Box<[u8]>> {
    let inner = registry().get(&lsn).cloned()?;
    inner.take_admitted(ns)
}

/// The decision for one handshake. `None`, an empty stream ID (handshake
/// v4 included) and any stream ID that is not UTF-8 get the default rule.
pub(crate) fn decide(table: &Table, stream_id: Option<&[u8]>) -> ListenRule {
    stream_id
        .and_then(|b| std::str::from_utf8(b).ok())
        // libsrt hands a handshake-v4 caller an empty string, not NULL.
        .filter(|id| !id.is_empty())
        .and_then(|id| table.rules.get(id))
        .unwrap_or(&table.default)
        .clone()
}

/// Whether a handshake-v4 caller must be refused. HSv4 keying happens after
/// the connection, and libsrt admits a v4 caller that never sends it, so
/// where a passphrase applies the session would run in clear. A `Reject`
/// rule keeps its own reason.
pub(crate) fn hsv4_refused(
    hs_version: c_int,
    listener_passphrase: bool,
    rule: &ListenRule,
) -> bool {
    hs_version < 5
        && match rule {
            ListenRule::Reject(_) => false,
            ListenRule::AcceptWith { .. } => true,
            ListenRule::Accept => listener_passphrase,
        }
}

/// Apply `rule` to the incoming socket `ns`: 0 accepts, -1 rejects (the
/// reason is already set on `ns`).
pub(crate) fn apply(ns: srt_sys::SRTSOCKET, rule: &ListenRule) -> c_int {
    match rule {
        ListenRule::Accept => 0,
        ListenRule::AcceptWith { passphrase } => match set_passphrase(ns, passphrase) {
            Ok(()) => 0,
            Err(e) => {
                tracing::warn!(error = %e, "listen rule: could not apply the passphrase; rejecting the caller");
                reject(ns, FIRST_APPLICATION_REASON)
            }
        },
        ListenRule::Reject(r) => reject(ns, r.raw()),
    }
}

fn reject(ns: srt_sys::SRTSOCKET, code: i32) -> c_int {
    // SAFETY: plain libsrt call on the socket libsrt handed the hook.
    unsafe { srt_sys::srt_setrejectreason(ns, code) };
    -1
}

// The `sockaddr` srt-sys's bindings declare: libc's on Unix (bindgen's copy
// is blocklisted and imported privately), bindgen's own on Windows.
#[cfg(unix)]
type BindingSockaddr = libc::sockaddr;
#[cfg(not(unix))]
type BindingSockaddr = srt_sys::sockaddr;

/// libsrt's listen callback, installed on every listener. Runs on libsrt's
/// receiver thread during the handshake.
extern "C" fn listen_hook(
    opaque: *mut c_void,
    ns: srt_sys::SRTSOCKET,
    hs_version: c_int,
    peer: *const BindingSockaddr,
    streamid: *const c_char,
) -> c_int {
    let decided = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let lsn = opaque as usize as srt_sys::SRTSOCKET;
        // Clone out and drop the registry lock before the table lock.
        let inner = registry().get(&lsn).cloned();
        let Some(inner) = inner else {
            // The listener is closing, and its decider and rules are gone:
            // refuse. libsrt has set `Fallback` as the reason already.
            return -1;
        };
        let stream_id = if streamid.is_null() {
            None
        } else {
            // SAFETY: libsrt passes a NUL-terminated string valid for the
            // duration of the call.
            Some(unsafe { CStr::from_ptr(streamid) }.to_bytes())
        };
        let rule = match ask_decider(&inner, hs_version, peer, stream_id.unwrap_or_default()) {
            Decided::Rule(rule) => rule,
            Decided::Refuse => return reject(ns, FIRST_APPLICATION_REASON),
            Decided::Table => decide(&inner.read(), stream_id),
        };
        // The listener began to close during the decision, or its decider
        // closed it: nobody is admitted onto it. libsrt has set `Fallback`
        // as the reason already; a decider's own reject keeps its reason.
        if !matches!(rule, ListenRule::Reject(_)) && inner.closed.load(Ordering::Acquire) {
            return -1;
        }
        let code = if hsv4_refused(hs_version, inner.listener_passphrase, &rule) {
            reject(ns, RejectReason::VersionUnsupported.raw())
        } else {
            apply(ns, &rule)
        };
        if code == 0 {
            inner.record_admitted(ns, stream_id.unwrap_or_default());
        }
        code
    }));
    match decided {
        Ok(code) => code,
        // A panic of this crate's own code: a decider's is caught where it
        // is asked.
        Err(payload) => {
            drop_payload(payload);
            reject(ns, FIRST_APPLICATION_REASON)
        }
    }
}

/// What a listener's decider made of one handshake.
enum Decided {
    /// It chose this rule.
    Rule(ListenRule),
    /// The caller is refused with `Fallback`: an address that is neither
    /// IPv4 nor IPv6, a reject code libsrt cannot send, or a panic.
    Refuse,
    /// No decider, or it answered `None`: the table decides.
    Table,
}

/// Drop what a panic carried. Any caller can set a decider's panic off, so
/// its payload is dropped, not leaked. Its `Drop` may panic too, and
/// nothing may unwind into libsrt: only what that second panic leaves is
/// forgotten.
fn drop_payload(payload: Box<dyn std::any::Any + Send>) {
    if let Err(again) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(again);
    }
}

/// Ask `inner`'s decider about one handshake. The one place the hook calls
/// a decider: the decider's `Arc` is cloned out of its slot here and
/// dropped before this returns, and no lock of this crate is held while
/// the decider runs. The thread reads as [`in_decider`] from before the
/// clone is taken until after it is dropped, and so until after a panic's
/// payload is: a panic of the decider, or of what it owns when dropped,
/// refuses the caller here and does not unwind.
fn ask_decider(
    inner: &Inner,
    hs_version: c_int,
    peer: *const BindingSockaddr,
    stream_id: &[u8],
) -> Decided {
    // Declared before the clone, so reset after the clone is dropped. The
    // clone is the decider's last reference when its listener was closed
    // during the decision, on another thread or by the decider itself; what
    // the decider owns is then dropped here, on libsrt's thread, where a
    // socket's close has to be deferred like one made inside the decision.
    let _marker = DeciderMarker::set();
    // Every early return comes before the clone, so none of them drops it.
    // The slot's guard is released at the end of the block.
    let (decider, peer_addr) = {
        let slot = inner.decider();
        match (slot.as_ref(), decode_peer(peer)) {
            (None, _) => return Decided::Table,
            (Some(_), None) => return Decided::Refuse,
            (Some(decider), Some(peer_addr)) => (decider.clone(), peer_addr),
        }
    };
    let handshake = Handshake {
        stream_id,
        peer_addr,
        handshake_version: u32::try_from(hs_version).unwrap_or(0),
    };
    let started = Instant::now();
    let called = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (decider.f)(&handshake)));
    let took = started.elapsed();
    // Everything the decision leaves behind is dropped here, under the
    // marker and by no unwind: the clone, which can be the last reference
    // (see above), then what a panic carried. Either can own a socket of
    // this port, and either's `Drop` can panic, which inside an unwind
    // would abort the process.
    let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(decider)));
    let answer = match (called, dropped) {
        (Ok(answer), Ok(())) => answer,
        (called, dropped) => {
            for payload in [called.err(), dropped.err()].into_iter().flatten() {
                drop_payload(payload);
            }
            return Decided::Refuse;
        }
    };
    let unsendable = answer.as_ref().is_some_and(|rule| validate(rule).is_err());
    inner.warn_decision(Instant::now(), took, unsendable);
    match answer {
        _ if unsendable => Decided::Refuse,
        Some(rule) => Decided::Rule(rule),
        None => Decided::Table,
    }
}

/// The handshake's source address, `None` unless IPv4 or IPv6.
fn decode_peer(peer: *const BindingSockaddr) -> Option<SocketAddr> {
    // SAFETY: libsrt passes its `sockaddr_any`, a union as large as a
    // `sockaddr_in6`, valid for the duration of the hook; `copy_from_raw`
    // copies `capacity()` bytes, that size, and reads nothing from a null
    // pointer.
    let os = unsafe {
        os_socketaddr::OsSocketAddr::copy_from_raw(
            peer.cast(),
            os_socketaddr::OsSocketAddr::new().capacity(),
        )
    };
    crate::addr::from_sockaddr(&os).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hsv4_refused_truth_table() {
        let with = ListenRule::AcceptWith {
            passphrase: Passphrase::new("amber-secret-123").unwrap(),
        };
        let reject = ListenRule::Reject(RejectReason::Forbidden);
        for (hs, pw, rule, want) in [
            (0, false, &ListenRule::Accept, false),
            (0, true, &ListenRule::Accept, true),
            (0, true, &with, true),
            (4, false, &ListenRule::Accept, false),
            (4, true, &ListenRule::Accept, true),
            (4, false, &with, true),
            (4, true, &with, true),
            (4, false, &reject, false),
            (4, true, &reject, false),
            (5, false, &ListenRule::Accept, false),
            (5, true, &ListenRule::Accept, false),
            (5, false, &with, false),
            (5, true, &with, false),
            (5, true, &reject, false),
        ] {
            assert_eq!(hsv4_refused(hs, pw, rule), want, "hs={hs} pw={pw} {rule:?}");
        }
    }

    #[test]
    fn reject_with_internal_reason_is_refused() {
        let rules = ListenRules::detached();
        assert!(matches!(
            rules.set("a", ListenRule::Reject(RejectReason::BadSecret)),
            Err(ListenRuleError::InternalReason(RejectReason::BadSecret))
        ));
        assert!(
            rules
                .set("a", ListenRule::Reject(RejectReason::Forbidden))
                .is_ok()
        );
        assert!(
            rules
                .set("b", ListenRule::Reject(RejectReason::Other(2042)))
                .is_ok()
        );
        assert!(matches!(
            rules.set_default(ListenRule::Reject(RejectReason::Timeout)),
            Err(ListenRuleError::InternalReason(_))
        ));
    }

    #[test]
    fn reject_code_libsrt_cannot_send_is_refused() {
        let rules = ListenRules::detached();
        let max = i32::MAX - 1000;
        assert!(
            rules
                .set("a", ListenRule::Reject(RejectReason::Other(max)))
                .is_ok()
        );
        for bad in [max + 1, i32::MAX] {
            assert!(matches!(
                rules.set("a", ListenRule::Reject(RejectReason::Other(bad))),
                Err(ListenRuleError::ReasonOutOfRange(_))
            ));
            assert!(matches!(
                rules.set_default(ListenRule::Reject(RejectReason::Other(bad))),
                Err(ListenRuleError::ReasonOutOfRange(_))
            ));
        }
    }

    #[test]
    fn decide_uses_default_for_missing_invalid_utf8_and_v4() {
        let rules = ListenRules::detached();
        rules
            .set("publish:amber", ListenRule::Reject(RejectReason::Conflict))
            .unwrap();
        rules
            .set_default(ListenRule::Reject(RejectReason::Overload))
            .unwrap();
        let t = rules.inner.table.read().unwrap();
        assert!(matches!(
            decide(&t, Some(b"publish:amber")),
            ListenRule::Reject(RejectReason::Conflict)
        ));
        assert!(matches!(
            decide(&t, Some(b"publish:other")),
            ListenRule::Reject(RejectReason::Overload)
        ));
        assert!(matches!(
            decide(&t, Some(b"\xff\xfe")),
            ListenRule::Reject(RejectReason::Overload)
        ));
        assert!(matches!(
            decide(&t, Some(b"")),
            ListenRule::Reject(RejectReason::Overload)
        ));
        assert!(matches!(
            decide(&t, None),
            ListenRule::Reject(RejectReason::Overload)
        ));
        drop(t);
        rules
            .set("", ListenRule::Reject(RejectReason::Conflict))
            .unwrap();
        let t = rules.inner.table.read().unwrap();
        assert!(matches!(
            decide(&t, Some(b"")),
            ListenRule::Reject(RejectReason::Overload)
        ));
        assert!(matches!(
            decide(&t, None),
            ListenRule::Reject(RejectReason::Overload)
        ));
        let long = "x".repeat(512);
        drop(t);
        rules.set(&long, ListenRule::Accept).unwrap();
        let t = rules.inner.table.read().unwrap();
        assert!(matches!(
            decide(&t, Some(long.as_bytes())),
            ListenRule::Accept
        ));
    }

    #[test]
    fn nul_key_is_refused_and_never_present() {
        let rules = ListenRules::detached();
        assert!(matches!(
            rules.set("cam\0x", ListenRule::Accept),
            Err(ListenRuleError::InteriorNul)
        ));
        assert!(rules.set("cam", ListenRule::Accept).is_ok());
        assert!(!rules.remove("cam\0x"));
        assert_eq!(rules.len(), 1);
    }

    #[test]
    fn closed_table_refuses_edits_and_reports_them() {
        let rules = ListenRules::detached();
        rules.inner.closed.store(true, Ordering::Release);
        assert!(matches!(
            rules.set("a", ListenRule::Accept),
            Err(ListenRuleError::Closed)
        ));
        assert!(matches!(
            rules.set_default(ListenRule::Accept),
            Err(ListenRuleError::Closed)
        ));
        assert!(!rules.remove("a"));
    }

    #[test]
    fn clear_keeps_the_default() {
        let rules = ListenRules::detached();
        rules.set("a", ListenRule::Accept).unwrap();
        rules
            .set_default(ListenRule::Reject(RejectReason::NotFound))
            .unwrap();
        rules.clear();
        assert_eq!(rules.len(), 0);
        let t = rules.inner.table.read().unwrap();
        assert!(matches!(
            decide(&t, Some(b"a")),
            ListenRule::Reject(RejectReason::NotFound)
        ));
    }

    #[test]
    fn debug_never_prints_a_passphrase() {
        let rules = ListenRules::detached();
        let pw = Passphrase::new("secretsecretsecret").unwrap();
        rules
            .set(
                "a",
                ListenRule::AcceptWith {
                    passphrase: pw.clone(),
                },
            )
            .unwrap();
        let rule = ListenRule::AcceptWith { passphrase: pw };
        for s in [format!("{rules:?}"), format!("{rule:?}")] {
            assert!(!s.contains("secretsecretsecret"), "{s}");
        }
    }

    #[test]
    fn admitted_records_are_bounded_and_an_evicted_socket_is_not_found() {
        let inner = Inner::new(false, None, ListenRule::Accept);
        for ns in 0..=ADMITTED_CAP as srt_sys::SRTSOCKET {
            inner.record_admitted(ns, b"cam");
        }
        assert_eq!(inner.admitted().len(), ADMITTED_CAP);
        assert_eq!(
            inner.take_admitted(0),
            None,
            "the oldest record was evicted"
        );
        let last = ADMITTED_CAP as srt_sys::SRTSOCKET;
        assert_eq!(inner.take_admitted(last).as_deref(), Some(&b"cam"[..]));
        assert_eq!(inner.take_admitted(last), None, "a record is taken once");
        assert_eq!(inner.admitted().len(), ADMITTED_CAP - 1);
    }

    #[test]
    fn apply_on_an_invalid_socket_rejects() {
        crate::init::ensure_initialized();
        // SRT_INVALID_SOCK: the option set fails → -1 (the Fallback path), never a panic.
        let pw = Passphrase::new("secretsecretsecret").unwrap();
        assert_eq!(
            apply(
                srt_sys::SRT_INVALID_SOCK,
                &ListenRule::AcceptWith { passphrase: pw }
            ),
            -1
        );
        assert_eq!(apply(srt_sys::SRT_INVALID_SOCK, &ListenRule::Accept), 0);
    }

    /// A table holding `decider`, bound to no socket.
    fn deciding(
        decider: impl Fn(&Handshake<'_>) -> Option<ListenRule> + Send + Sync + 'static,
    ) -> Inner {
        Inner::new(false, Some(ListenDecider::new(decider)), ListenRule::Accept)
    }

    /// Ask `inner`'s decider about a version-5 caller from 127.0.0.1:9, as
    /// the hook does.
    fn ask(inner: &Inner, stream_id: &[u8]) -> Decided {
        let peer = crate::addr::to_sockaddr("127.0.0.1:9".parse().unwrap());
        ask_decider(inner, 5, peer.as_ptr().cast(), stream_id)
    }

    /// A decider's last reference can be the hook's, and what it owns can
    /// panic when dropped. An unwind that dropped it would then be a panic
    /// inside a panic, which aborts the process.
    #[test]
    fn a_panicking_decider_whose_own_drop_panics_does_not_abort_the_process() {
        struct PanicsWhenDropped;
        impl Drop for PanicsWhenDropped {
            fn drop(&mut self) {
                panic!("what the decider owns panics when dropped");
            }
        }

        // An abort takes the whole process with it.
        if !crate::exit_guard::tests::in_own_process(
            "listen_rules::tests::a_panicking_decider_whose_own_drop_panics_does_not_abort_the_process",
        ) {
            return;
        }
        let own: Arc<Mutex<Option<ListenRules>>> = Arc::default();
        let inner = {
            let own = own.clone();
            let owned = PanicsWhenDropped;
            Arc::new(deciding(move |_| {
                let _owned = &owned;
                // As when the listener is closed from another thread
                // mid-decision: the running call's clone is the last
                // reference.
                let rules = own.lock().unwrap().take().expect("filled");
                drop(rules.inner.decider().take());
                panic!("the decider panics");
            }))
        };
        *own.lock().unwrap() = Some(ListenRules {
            inner: inner.clone(),
        });
        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask(&inner, b"cam")));
        assert!(
            matches!(asked, Ok(Decided::Refuse)),
            "neither panic unwinds into the hook, and the caller is refused"
        );
        assert!(!in_decider(), "the marker is reset when the decision ends");
    }

    /// What a decider's panic carries can own a socket of the port, as the
    /// decider can: it is dropped inside the decision too, where a close is
    /// handed to another thread, and the caller is refused.
    #[test]
    fn a_panicking_deciders_payload_is_dropped_under_the_marker() {
        /// Records, when dropped, whether its thread was inside a decider.
        struct Payload(Arc<Mutex<Option<bool>>>);
        impl Drop for Payload {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = Some(in_decider());
            }
        }

        let seen: Arc<Mutex<Option<bool>>> = Arc::default();
        let inner = {
            let seen = seen.clone();
            deciding(move |_| std::panic::panic_any(Payload(seen.clone())))
        };
        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask(&inner, b"cam")));
        assert!(
            matches!(asked, Ok(Decided::Refuse)),
            "a decider's panic refuses the caller and does not unwind into the hook"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            Some(true),
            "the payload was dropped inside the decision"
        );
        assert!(!in_decider(), "the marker is reset when the decision ends");
    }

    /// A decider that answers, and whose state then panics when the hook's
    /// clone, its last reference, is dropped: the caller is refused.
    #[test]
    fn a_decider_whose_own_drop_panics_after_its_answer_refuses_the_caller() {
        struct PanicsWhenDropped;
        impl Drop for PanicsWhenDropped {
            fn drop(&mut self) {
                panic!("what the decider owns panics when dropped");
            }
        }

        let own: Arc<Mutex<Option<ListenRules>>> = Arc::default();
        let inner = {
            let own = own.clone();
            let owned = PanicsWhenDropped;
            Arc::new(deciding(move |_| {
                let _owned = &owned;
                let rules = own.lock().unwrap().take().expect("filled");
                drop(rules.inner.decider().take());
                Some(ListenRule::Accept)
            }))
        };
        *own.lock().unwrap() = Some(ListenRules {
            inner: inner.clone(),
        });
        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask(&inner, b"cam")));
        assert!(
            matches!(asked, Ok(Decided::Refuse)),
            "the panic refuses the caller and does not unwind into the hook"
        );
        assert!(!in_decider(), "the marker is reset when the decision ends");
    }

    #[test]
    fn handshake_debug_never_prints_the_stream_id() {
        let hs = Handshake {
            stream_id: b"secret-cam-7",
            peer_addr: "127.0.0.1:9".parse().unwrap(),
            handshake_version: 5,
        };
        let shown = format!("{hs:?}");
        assert!(!shown.contains("secret-cam-7"), "{shown}");
        assert!(shown.contains("stream_id_len: 12"), "{shown}");
        let cfg = crate::SrtListenerConfig {
            decider: Some(ListenDecider::new(|_| None)),
            ..Default::default()
        };
        let shown = format!("{cfg:?}");
        assert!(
            shown.contains("decider: Some(ListenDecider { .. })"),
            "{shown}"
        );
        // The decider takes no auto trait from the config or the builder.
        fn auto_traits<T: UnwindSafe + RefUnwindSafe + Send + Sync>() {}
        auto_traits::<crate::SrtListenerConfig>();
        auto_traits::<crate::SrtListenerBuilder>();
    }

    #[test]
    fn a_decider_reject_libsrt_cannot_send_becomes_fallback() {
        let inner = deciding(|hs| {
            Some(ListenRule::Reject(match hs.stream_id() {
                b"internal" => RejectReason::BadSecret,
                b"max" => RejectReason::Other(i32::MAX),
                b"edge" => RejectReason::Other(MAX_APPLICATION_REASON),
                _ => RejectReason::Forbidden,
            }))
        });
        assert!(matches!(ask(&inner, b"internal"), Decided::Refuse));
        assert!(matches!(ask(&inner, b"max"), Decided::Refuse));
        assert!(matches!(
            ask(&inner, b"edge"),
            Decided::Rule(ListenRule::Reject(RejectReason::Other(
                MAX_APPLICATION_REASON
            )))
        ));
        assert!(matches!(
            ask(&inner, b"cam"),
            Decided::Rule(ListenRule::Reject(RejectReason::Forbidden))
        ));
    }

    #[test]
    fn a_handshake_from_an_address_that_is_not_ip_is_refused_without_asking() {
        let asked = Arc::new(AtomicBool::new(false));
        let inner = {
            let asked = asked.clone();
            deciding(move |_| {
                asked.store(true, Ordering::SeqCst);
                Some(ListenRule::Accept)
            })
        };
        // An all-zero address: family 0.
        let unspecified = os_socketaddr::OsSocketAddr::new();
        let decided = ask_decider(&inner, 5, unspecified.as_ptr().cast(), b"cam");
        assert!(matches!(decided, Decided::Refuse));
        assert!(matches!(
            ask_decider(&inner, 5, std::ptr::null(), b"cam"),
            Decided::Refuse
        ));
        assert!(!asked.load(Ordering::SeqCst));
    }

    #[test]
    fn the_peer_address_is_decoded_exactly_for_ipv4_and_ipv6() {
        for s in ["127.0.0.1:9", "[::1]:9000"] {
            let a: SocketAddr = s.parse().unwrap();
            let os = crate::addr::to_sockaddr(a);
            assert_eq!(decode_peer(os.as_ptr().cast()), Some(a), "{s}");
        }
        // A link-local address keeps its flow label and scope.
        let v6 = SocketAddr::V6(std::net::SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            4242,
            7,
            2,
        ));
        let os = crate::addr::to_sockaddr(v6);
        let got = decode_peer(os.as_ptr().cast()).expect("an IPv6 address");
        assert_eq!(got, v6);
        let SocketAddr::V6(got) = got else {
            unreachable!()
        };
        assert_eq!((got.flowinfo(), got.scope_id()), (7, 2));
    }

    #[test]
    #[tracing_test::traced_test]
    fn a_slow_decision_logs_one_line_per_window_with_its_duration_and_no_stream_id() {
        let warnings = || {
            let n = std::cell::Cell::new(0);
            logs_assert(|lines: &[&str]| {
                n.set(
                    lines
                        .iter()
                        .filter(|l| l.contains("SRT listener: a decider"))
                        .count(),
                );
                Ok(())
            });
            n.get()
        };
        // A 50 ms decision, on this thread: libsrt's thread is not in the
        // test's span.
        let slow = deciding(|_| {
            std::thread::sleep(Duration::from_millis(50));
            None
        });
        assert!(matches!(ask(&slow, b"secret-cam-7"), Decided::Table));
        assert_eq!(warnings(), 1);
        assert!(logs_contain("duration_ms="));
        assert!(!logs_contain("secret-cam-7"));

        // One line per 10 s per listener, of either kind.
        let inner = Inner::new(false, None, ListenRule::Accept);
        let t0 = Instant::now();
        inner.warn_decision(t0, Duration::from_millis(49), false);
        assert_eq!(warnings(), 1, "a decision under 50 ms logs nothing");
        inner.warn_decision(t0, Duration::from_millis(50), false);
        assert_eq!(warnings(), 2);
        inner.warn_decision(t0 + Duration::from_secs(1), Duration::from_secs(2), false);
        inner.warn_decision(t0 + Duration::from_secs(2), Duration::ZERO, true);
        assert_eq!(warnings(), 2, "nothing more inside the window");
        inner.warn_decision(t0 + Duration::from_secs(10), Duration::ZERO, true);
        assert_eq!(
            warnings(),
            3,
            "an unsendable code once the window has passed"
        );
        assert!(logs_contain("a reject code libsrt cannot send"));
    }

    #[test]
    fn the_decider_slot_is_unlocked_while_the_decider_runs() {
        let own: Arc<Mutex<Option<ListenRules>>> = Arc::default();
        let free: Arc<Mutex<Option<bool>>> = Arc::default();
        let inner = {
            let (own, free) = (own.clone(), free.clone());
            Arc::new(deciding(move |_| {
                let rules = own.lock().unwrap().clone().expect("filled");
                *free.lock().unwrap() = Some(rules.inner.decider.try_lock().is_ok());
                None
            }))
        };
        *own.lock().unwrap() = Some(ListenRules {
            inner: inner.clone(),
        });
        assert!(matches!(ask(&inner, b"cam"), Decided::Table));
        // Break the cycle the slot makes.
        own.lock().unwrap().take();
        assert_eq!(
            *free.lock().unwrap(),
            Some(true),
            "the decider slot's lock is free while the decider runs"
        );
    }

    #[test]
    fn a_decider_whose_last_reference_the_hook_holds_is_dropped_under_the_marker() {
        /// Records, when dropped, whether its thread was inside a decider.
        struct Owned(Arc<Mutex<Option<bool>>>);
        impl Drop for Owned {
            fn drop(&mut self) {
                *self.0.lock().unwrap() = Some(in_decider());
            }
        }

        for panics in [false, true] {
            let own: Arc<Mutex<Option<ListenRules>>> = Arc::default();
            let seen: Arc<Mutex<Option<bool>>> = Arc::default();
            let inner = {
                let own = own.clone();
                let owned = Owned(seen.clone());
                Arc::new(deciding(move |_| {
                    let _owned = &owned;
                    // What `uninstall` does when the listener is closed from
                    // another thread mid-decision: the slot is emptied, and
                    // the running call's clone is the last reference.
                    let rules = own.lock().unwrap().take().expect("filled");
                    drop(rules.inner.decider().take());
                    assert!(!panics, "the decider panics");
                    None
                }))
            };
            *own.lock().unwrap() = Some(ListenRules {
                inner: inner.clone(),
            });
            assert!(!in_decider());
            let asked =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ask(&inner, b"cam")));
            let asked = asked.unwrap_or_else(|_| panic!("panics={panics}: the decision unwound"));
            assert_eq!(
                matches!(asked, Decided::Refuse),
                panics,
                "panics={panics}: a panic, and only a panic, refuses the caller"
            );
            assert!(
                !in_decider(),
                "panics={panics}: the marker is reset when the decision ends"
            );
            assert_eq!(
                *seen.lock().unwrap(),
                Some(true),
                "panics={panics}: what the decider owned was dropped inside the decision"
            );
        }
    }

    #[test]
    fn the_hook_refuses_a_handshake_whose_listener_has_no_registry_entry() {
        // No listener is registered under an invalid socket: the arm a
        // handshake reaches while its listener is closing.
        let opaque = srt_sys::SRT_INVALID_SOCK as usize as *mut c_void;
        let code = listen_hook(
            opaque,
            srt_sys::SRT_INVALID_SOCK,
            5,
            std::ptr::null(),
            std::ptr::null(),
        );
        assert_eq!(code, -1);
    }
}
