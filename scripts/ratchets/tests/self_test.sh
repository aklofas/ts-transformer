#!/usr/bin/env bash
# Negative-case self-test for the fail-closed ratchets: proves they actually
# DETECT their failure mode rather than passing on a clean tree. Hermetic:
# builds synthetic fixtures in a tmpdir, so it never depends on the real
# source tree.
#
# Gated by scripts/check/repo/ratchet-self-test.sh, which ci.yml runs on
# linux-x86_64.
#
# The whole error-mapping coverage scaffold is gone: the `rust` driver (the
# C binding's per-transport `*_error_to_code` converters were deleted for
# `tst_pipeline::binding::BindingError`), the `py` / `pyarm` driver (tst-py
# has no per-kind `make_<proto>_error` call sites or hand-written
# per-variant mapper arms left to count), and the `java` rail — at which
# point `scripts/ratchets/lib/coverage.sh` and
# `scripts/ratchets/error-mapping.tsv` had no reader at all and went too.
# What all three were guarding is now one Rust table:
# the exhaustive `kind()` of each tst-core error and the wildcard-free maps
# in `kind.rs` (the compiler), `scripts/check/repo/kind-equivalence.sh`, and
# binding-side `raise.rs::check_error_kinds` at `import tstrans`.
#
# The surviving cases are the C-header rail's and the duplicate-test-helper
# rail's.
set -uo pipefail
DIR="$(cd "$(dirname "$0")/.." && pwd)"          # scripts/ratchets

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

fail=0
expect() { # <desc> <want_rc> <cmd...>
    local desc="$1" want="$2"; shift 2
    "$@" >"$tmp/out" 2>&1; local got=$?
    if [[ "$got" == "$want" ]]; then
        echo "ok: $desc"
    else
        echo "FAIL: $desc (got rc=$got want=$want)"; sed 's/^/    /' "$tmp/out"; fail=1
    fi
}

# expect_out <desc> <text> : the last expect's output holds <text>.
expect_out() { grep -qF -- "$2" "$tmp/out" || { echo "FAIL: $1: the output lacks: $2"; sed 's/^/    /' "$tmp/out"; fail=1; }; }

# plant <file> <from> <to> : replace every <from> (a sed BRE, no `|`) with <to>
# in <file>. Portable: no `sed -i`.
plant() { sed "s|$2|$3|g" "$1" > "$1.new" && mv "$1.new" "$1"; }

SG="$DIR/../check/c/snapshot-getters.sh"

# ---- locks taken with the GIL held (same script, check 2) ------------------
# A `.lock()` outside `detach(` must be caught unless its function is
# allowlisted with a reason — per TYPE, so allowlisting one class's getter
# does not excuse another's of the same name. A lock taken inside
# `detach(` must not be reported, one inside an `attach(` nested in
# it must; a stale row, a row without a reason and an empty scan all fail.
mkdir -p "$tmp/gl/held" "$tmp/gl/clean"
cat > "$tmp/gl/held/shell.rs" <<'EOF'
impl Publisher {
    fn push(&self, py: Python<'_>, data: &[u8]) -> PyResult<()> {
        // the defect: .lock() here, guard held across the GIL release
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| poisoned())?;
        py.detach(|| guard.push(data)).map_err(to_py)
    }
    fn local_addr(&self) -> String {
        self.inner.lock().unwrap().local_addr()
    }
    fn stats(&self, py: Python<'_>) -> Stats {
        py.detach(|| self.inner.lock().unwrap().stats())
    }
    fn recv(&self, py: Python<'_>) -> Vec<u8> {
        crate::util::allow_threads_parking(py, || self.inner.lock().unwrap().recv())
    }
    fn add_sink(&self, py: Python<'_>, cb: Py<PyAny>) {
        let errors = self.errors.clone();
        py.detach(move || {
            self.inner.lock().unwrap().add_sink(Box::new(move |pkt: &[u8]| {
                Python::attach(|py| {
                    if let Err(e) = cb.call1(py, (pkt,)) {
                        *errors.lock().unwrap() = Some(e);
                    }
                });
            }));
        })
    }
}

impl Handle {
    fn local_addr(&self) -> String {
        self.inner.lock().unwrap().local_addr()
    }
}
#[cfg(test)]
mod tests {
    fn in_a_test() { M.lock().unwrap(); }
}
EOF
cat > "$tmp/gl/clean/shell.rs" <<'EOF'
impl Publisher {
    fn stats(&self, py: Python<'_>) -> Stats {
        py.detach(|| self.inner.lock().unwrap().stats())
    }
    fn local_addr(&self) -> String { self.local_addr.to_string() }
}
EOF
GLF="$tmp/gl/held/shell.rs"
printf '# none\n' > "$tmp/gl/empty.tsv"
printf '%s\t%s\t%s\t%s\n' "$GLF" Publisher::push inner "fixture" "$GLF" Publisher::local_addr inner "fixture" \
                      "$GLF" Publisher::add_sink errors "fixture" "$GLF" Handle::local_addr inner "fixture" > "$tmp/gl/listed.tsv"
printf '%s\t%s\t%s\t%s\n' "$GLF" Publisher::push inner "fixture" "$GLF" Publisher::local_addr inner "fixture" \
                      "$GLF" Publisher::add_sink errors "fixture" > "$tmp/gl/othertype.tsv"
{ cat "$tmp/gl/listed.tsv"; printf '%s\t%s\t%s\t%s\n' "$GLF" Publisher::stats inner "fixture"; } > "$tmp/gl/stale.tsv"
{ grep -v 'Handle::' "$tmp/gl/listed.tsv"; printf '%s\t%s\t%s\n' "$GLF" Handle::local_addr inner; } > "$tmp/gl/noreason.tsv"
{ cat "$tmp/gl/listed.tsv"; printf '%s\t%s\t%s\t%s\n' "$GLF" Publisher::recv inner "fixture"; } > "$tmp/gl/stale_parking.tsv"

expect "gil locks: a .lock() taken with the GIL held is caught"         1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/held"  SG_LOCK_ALLOWLIST="$tmp/gl/empty.tsv"     bash "$SG"
expect "gil locks: the same functions, allowlisted, pass"               0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/held"  SG_LOCK_ALLOWLIST="$tmp/gl/listed.tsv"    bash "$SG"
expect "gil locks: a row for one type does not excuse another's getter" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/held"  SG_LOCK_ALLOWLIST="$tmp/gl/othertype.tsv" bash "$SG"
expect "gil locks: a lock inside detach is not a finding (stale row fails)" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/held" SG_LOCK_ALLOWLIST="$tmp/gl/stale.tsv" bash "$SG"
expect "gil locks: a lock inside allow_threads_parking is not a finding (stale row fails)" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/held" SG_LOCK_ALLOWLIST="$tmp/gl/stale_parking.tsv" bash "$SG"
expect "gil locks: an allowlist row without a reason fails"             1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/held"  SG_LOCK_ALLOWLIST="$tmp/gl/noreason.tsv"  bash "$SG"
expect "gil locks: a scan that matches nothing fails closed"            1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/clean" SG_LOCK_ALLOWLIST="$tmp/gl/empty.tsv"     bash "$SG"

# ---- gil locks: a ParkingSlot wait is a lock ------------------------------
# The slot's mutex is taken inside tst-pipeline, so the binding shows no
# `.lock()`: its waiting calls are the lock forms to scan. A bare
# `run_parking` with the GIL held fails; the same inside
# `allow_threads_parking` is no finding, and neither is a call of the
# binding type's own method of the same name (`self.take_for_conversion(`).
mkdir -p "$tmp/gl/slot"
cat > "$tmp/gl/slot/shell.rs" <<'EOF'
impl Session {
    fn data(&self, py: Python<'_>, b: &[u8]) -> PyResult<()> {
        self.slot.run_parking(|live| live.send(b)).map_err(to_py)
    }
    fn pause(&self, py: Python<'_>) -> PyResult<()> {
        crate::util::allow_threads_parking(py, || {
            self.slot
                .run_parking(|live| live.pause())
        })
        .map_err(to_py)
    }
    fn count(&self) -> u64 {
        self.slot.run(|live| live.count()).unwrap()
    }
    fn close(&self) {
        let _ = self.slot.take_for_close();
    }
    fn drop(&mut self) {
        self.slot
            .end(|live| drop(live));
    }
    fn teardown(&self, py: Python<'_>) {
        // The type's own method of that name.
        let _ = self.end(py);
    }
    fn into_sender(&self) -> Live {
        self.slot.take_for_conversion().unwrap()
    }
    fn into_mux_sender(&self, py: Python<'_>) -> PyResult<Live> {
        // The type's own method of that name, which releases the GIL itself.
        self.take_for_conversion(py, "into_mux_sender")
    }
}
EOF
GLS="$tmp/gl/slot/shell.rs"
printf '%s\t%s\t%s\t%s\n' "$GLS" Session::data slot "fixture" "$GLS" Session::count slot "fixture" \
                      "$GLS" Session::close slot "fixture" "$GLS" Session::drop slot "fixture" \
                      "$GLS" Session::into_sender slot "fixture" > "$tmp/gl/slot.tsv"
{ cat "$tmp/gl/slot.tsv"; printf '%s\t%s\t%s\t%s\n' "$GLS" Session::pause slot "fixture"; } > "$tmp/gl/slot_stale.tsv"
expect "gil locks: a ParkingSlot wait with the GIL held is caught" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/slot" SG_LOCK_ALLOWLIST="$tmp/gl/empty.tsv" bash "$SG"
for w in Session::data Session::count Session::close Session::drop Session::into_sender; do
    expect_out "gil locks: the slot wait in $w" "$w"
done
expect "gil locks: the slot waits, allowlisted, pass" 0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/slot" SG_LOCK_ALLOWLIST="$tmp/gl/slot.tsv" bash "$SG"
expect "gil locks: a slot wait inside allow_threads_parking is not a finding (stale row fails)" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/slot" SG_LOCK_ALLOWLIST="$tmp/gl/slot_stale.tsv" bash "$SG"
expect_out "gil locks: the stale slot row" "Session::pause"

# ---- gil locks: every lock spelling, and a lock inside a macro body -------
# A line scanner looking only for `.lock()` misses `.read()` / `.write()` /
# `.try_lock()` / the UFCS forms, and a lock taken inside a macro_rules!
# body has no enclosing `fn` the scanner can attribute it to — it must be
# a hard failure, not a silent skip.
mkdir -p "$tmp/gl/rwlock" "$tmp/gl/macro"
cat > "$tmp/gl/rwlock/shell.rs" <<'EOF'
impl Publisher {
    fn local_addr(&self) -> String {
        self.inner.read().unwrap().local_addr()
    }
    fn set_name(&self, n: &str) {
        self.inner.write().unwrap().name = n.into();
    }
    fn peek(&self) -> bool {
        self.inner.try_lock().is_ok()
    }
    fn ufcs(&self) -> u64 {
        Mutex::lock(&self.inner).unwrap().count
    }
}
EOF
printf '%s\t%s\t%s\t%s\n' "$tmp/gl/rwlock/shell.rs" Publisher::local_addr inner "fixture" \
                      "$tmp/gl/rwlock/shell.rs" Publisher::set_name  inner "fixture" \
                      "$tmp/gl/rwlock/shell.rs" Publisher::peek      inner "fixture" \
                      "$tmp/gl/rwlock/shell.rs" Publisher::ufcs      inner "fixture" > "$tmp/gl/rwlock-allow.tsv"
cat > "$tmp/gl/macro/shell.rs" <<'EOF'
macro_rules! held_guard {
    ($m:expr) => { $m.lock().unwrap() };
}
impl Publisher {
    fn push(&self, py: Python<'_>) {
        let guard = held_guard!(self.inner);
        py.detach(|| std::thread::yield_now());
        drop(guard);
    }
}
fn allowed() {
    let guard = SAFE.lock().unwrap();
    drop(guard);
}
EOF
printf '%s\t%s\t%s\t%s\n' "$tmp/gl/macro/shell.rs" allowed SAFE 'SAFE has no holder that releases the GIL' > "$tmp/gl/macro-allow.tsv"

# `fn` was never reset at a closing brace, so a macro_rules! body AFTER a
# function inherited that function's name and
# its allowlist row silently excused it. Here `allowed` comes FIRST (its own
# closing `}` must clear `fn`) and the macro comes after; with only `allowed`
# allowlisted, the macro's lock must still be a hard <unattributed:...>
# failure, not silently excused by `allowed`'s row.
mkdir -p "$tmp/gl/macro-after-fn"
cat > "$tmp/gl/macro-after-fn/shell.rs" <<'EOF'
fn allowed() {
    let guard = SAFE.lock().unwrap();
    drop(guard);
}
macro_rules! held_guard {
    ($m:expr) => { $m.lock().unwrap() };
}
EOF
printf '%s\t%s\t%s\t%s\n' "$tmp/gl/macro-after-fn/shell.rs" allowed SAFE 'SAFE has no holder that releases the GIL' > "$tmp/gl/macro-after-fn-allow.tsv"

expect "gil locks: .read()/.write()/.try_lock()/UFCS spellings are caught" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/rwlock" SG_LOCK_ALLOWLIST="$tmp/gl/empty.tsv" bash "$SG"
expect "gil locks: allowlisting all four rwlock/UFCS functions passes"    0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/rwlock" SG_LOCK_ALLOWLIST="$tmp/gl/rwlock-allow.tsv" bash "$SG"
expect "gil locks: a lock inside a macro body is refused, not skipped"    1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/macro"  SG_LOCK_ALLOWLIST="$tmp/gl/macro-allow.tsv" bash "$SG"
expect "gil locks: a macro body AFTER an allowlisted fn is not excused by that fn's row" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/macro-after-fn" SG_LOCK_ALLOWLIST="$tmp/gl/macro-after-fn-allow.tsv" bash "$SG"

# ---- gil locks: a UFCS spelling's trailing "(" must stay paren-balanced ---
# The UFCS forms end in "(" with an
# argument following, not a balanced "()" like the dotted spellings. Skipping
# that "(" without counting it under-closes `at`/`wg` when its matching ")"
# is later seen, so a second lock later in the SAME detach block was
# misclassified as GIL-held. `inside` (two UFCS/dotted locks back to back,
# both inside detach) must never be flagged; `outside` (a bare UFCS
# lock with the GIL held) must.
mkdir -p "$tmp/gl/ufcs-paren"
cat > "$tmp/gl/ufcs-paren/shell.rs" <<'EOF'
impl Publisher {
    fn inside(&self, py: Python<'_>) -> u64 {
        py.detach(|| {
            let a = Mutex::lock(&self.x).unwrap().count;
            let b = self.y.lock().unwrap().count;
            a + b
        })
    }
    fn outside(&self) -> u64 {
        Mutex::lock(&self.x).unwrap().count
    }
}
EOF
printf '%s\t%s\t%s\t%s\n' "$tmp/gl/ufcs-paren/shell.rs" Publisher::outside x "fixture" > "$tmp/gl/ufcs-paren-allow.tsv"

expect "gil locks: a UFCS lock immediately followed by another, both inside detach, is never a finding (only the outside one is)" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/ufcs-paren" SG_LOCK_ALLOWLIST="$tmp/gl/empty.tsv" bash "$SG"
expect "gil locks: allowlisting only the outside UFCS lock passes"                                                                      0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/ufcs-paren" SG_LOCK_ALLOWLIST="$tmp/gl/ufcs-paren-allow.tsv" bash "$SG"

# ---- gil locks: detach( / attach( match only as whole names -------------
# `py.detach(` and `Python::attach(` are the GIL release and re-acquire;
# `foo_detach(` is not a release (its lock is GIL-held, a finding) and
# `reattach(` inside a detach block is not a re-acquire (its lock stays
# released, not a finding). The exact pair below passes; dropping
# fake_release from it fails, and adding reattach_inside to it fails stale.
mkdir -p "$tmp/gl/anchor"
cat > "$tmp/gl/anchor/shell.rs" <<'EOF'
impl Publisher {
    fn fake_release(&self) -> u64 {
        self.foo_detach(|| self.x.lock().unwrap().count)
    }
    fn reattach_inside(&self, py: Python<'_>) -> u64 {
        py.detach(|| self.reattach(|| self.x.lock().unwrap().count))
    }
    fn real_attach(&self, py: Python<'_>) {
        py.detach(|| Python::attach(|_py| { self.x.lock().unwrap(); }))
    }
}
EOF
GLA="$tmp/gl/anchor/shell.rs"
printf '%s\t%s\t%s\t%s\n' "$GLA" Publisher::fake_release x "fixture" "$GLA" Publisher::real_attach x "fixture" > "$tmp/gl/anchor-allow.tsv"
printf '%s\t%s\t%s\t%s\n' "$GLA" Publisher::real_attach x "fixture" > "$tmp/gl/anchor-nofake.tsv"
{ cat "$tmp/gl/anchor-allow.tsv"; printf '%s\t%s\t%s\t%s\n' "$GLA" Publisher::reattach_inside x "fixture"; } > "$tmp/gl/anchor-stale.tsv"

expect "gil locks: py.detach( and Python::attach( still match as whole names" 0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/anchor" SG_LOCK_ALLOWLIST="$tmp/gl/anchor-allow.tsv"  bash "$SG"
expect "gil locks: foo_detach( is not a GIL release"                         1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/anchor" SG_LOCK_ALLOWLIST="$tmp/gl/anchor-nofake.tsv" bash "$SG"
expect "gil locks: reattach( is not a GIL re-acquire (stale row fails)"      1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/anchor" SG_LOCK_ALLOWLIST="$tmp/gl/anchor-stale.tsv"  bash "$SG"

# ---- gil locks: a slot query through any receiver -----------------------
# A slot query is matched as `.run(`, whatever the receiver: a local that
# borrows the slot, or a field not named `slot`, with or without `move`.
mkdir -p "$tmp/gl/receiver"
cat > "$tmp/gl/receiver/shell.rs" <<'EOF'
impl Session {
    fn stats(&self) -> u64 {
        let session = &self.slot;
        session.run(|live| live.count()).unwrap()
    }
    fn peek(&self) -> u64 {
        self.push_slot.run(move |live| live.count()).unwrap()
    }
    fn parked(&self, py: Python<'_>) -> u64 {
        crate::util::allow_threads_parking(py, || self.push_slot.run(|live| live.count())).unwrap()
    }
}
EOF
GLR="$tmp/gl/receiver/shell.rs"
printf '%s\t%s\t%s\t%s\n' "$GLR" Session::stats session "fixture" "$GLR" Session::peek push_slot "fixture" > "$tmp/gl/receiver.tsv"
expect "gil locks: a slot query through another receiver is caught" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/receiver" SG_LOCK_ALLOWLIST="$tmp/gl/empty.tsv" bash "$SG"
expect_out "gil locks: the query through a local" "Session::stats"
expect_out "gil locks: the query through another field" "Session::peek"
expect "gil locks: the two queries, allowlisted by their receivers, pass" 0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/receiver" SG_LOCK_ALLOWLIST="$tmp/gl/receiver.tsv" bash "$SG"

# ---- gil locks: a row allows one lock, not the function ------------------
# A row names the lock it allows (the receiver before the lock call, found
# across line breaks; a UFCS lock's argument), so a second lock taken in a
# listed function is reported and a row whose lock the function no longer
# takes is stale.
mkdir -p "$tmp/gl/twolocks"
cat > "$tmp/gl/twolocks/shell.rs" <<'EOF'
fn poison_for_test(s: &Session, py: Python<'_>) {
    let _plane = s.data_plane.lock();
    let _client = s.client.lock();
}
impl Publisher {
    fn split(&self) -> u64 {
        let n = self
            .inner
            .lock()
            .unwrap()
            .count;
        n + Mutex::lock(&self.other).unwrap().count
    }
}
EOF
GLT="$tmp/gl/twolocks/shell.rs"
printf '%s\t%s\t%s\t%s\n' "$GLT" poison_for_test data_plane "fixture" "$GLT" poison_for_test client "fixture" \
                          "$GLT" Publisher::split inner "fixture" "$GLT" Publisher::split other "fixture" > "$tmp/gl/twolocks.tsv"
grep -v "client" "$tmp/gl/twolocks.tsv" > "$tmp/gl/twolocks-noclient.tsv"
grep -v "other" "$tmp/gl/twolocks.tsv" > "$tmp/gl/twolocks-noother.tsv"
{ cat "$tmp/gl/twolocks.tsv"; printf '%s\t%s\t%s\t%s\n' "$GLT" poison_for_test gone "fixture"; } > "$tmp/gl/twolocks-stale.tsv"
expect "gil locks: every lock of a function, allowlisted by name, passes" 0 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/twolocks" SG_LOCK_ALLOWLIST="$tmp/gl/twolocks.tsv" bash "$SG"
expect "gil locks: a second lock in a listed function is caught" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/twolocks" SG_LOCK_ALLOWLIST="$tmp/gl/twolocks-noclient.tsv" bash "$SG"
expect_out "gil locks: the unlisted lock is named" "$(printf 'poison_for_test\tclient')"
expect "gil locks: a UFCS lock is named by its argument" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/twolocks" SG_LOCK_ALLOWLIST="$tmp/gl/twolocks-noother.tsv" bash "$SG"
expect_out "gil locks: the UFCS lock is named" "$(printf 'Publisher::split\tother')"
expect "gil locks: a row naming a lock the function no longer takes is stale" 1 env SG_ONLY_LOCKS=1 SG_LOCK_ROOTS="$tmp/gl/twolocks" SG_LOCK_ALLOWLIST="$tmp/gl/twolocks-stale.tsv" bash "$SG"
expect_out "gil locks: the stale lock row" "$(printf 'poison_for_test\tgone')"

# ---- Python address tuples (scripts/check/python/address-tuples.sh) ------
# A getter returning `(host, port)` builds it with util::addr_tuple: an
# address taken apart (`.ip()`) outside util.rs fails, so does an
# address-returning function (signature on one line or several) that never
# calls the helper; so do the path form `SocketAddr::ip(&a)`, a return type
# spelled through an alias (or an alias of one), a helper named only in a
# string, and a function that calls the helper in one branch and reads
# `.port()` in another; util.rs itself, comments, strings and a helper call
# pass; a scan with no address-returning function fails closed.
AT="$DIR/../check/python/address-tuples.sh"
mkdir -p "$tmp/at/bypass" "$tmp/at/clean" "$tmp/at/none"
cat > "$tmp/at/bypass/srt.rs" <<'EOF'
impl PySocket {
    fn peer_addr(&self, py: Python<'_>) -> PyResult<(String, u16)> {
        let addr = self.peer()?;
        Ok((addr.ip().to_string(), addr.port()))
    }
    fn local_addr(
        &self,
    ) -> PyResult<crate::util::PyAddr> {
        let a = self.local()?;
        Ok((format!("{a}"), 0))
    }
    fn test_only(&self) -> PyResult<PyAddr> {
        crate::util::addr_tuple_for_test("::1", 1, 0)
    }
    fn decoy(&self) -> PyResult<PyAddr> {
        let my_addr_tuple = (self.text(), 0);
        Ok(my_addr_tuple)
    }
}
EOF
cat > "$tmp/at/clean/srt.rs" <<'EOF'
impl PySocket {
    // `.ip()` in a comment is no finding.
    fn peer_addr(&self, py: Python<'_>) -> PyResult<(String, u16)> {
        Ok(crate::util::addr_tuple(self.peer()?))
    }
    fn source(&self) -> Option<crate::util::PyAddr> {
        crate::util::peer_addr_tuple(self.handles.source.as_ref())
    }
    fn remote(&self) -> Option<PyAddr> {
        self.remote.map(crate::util::addr_tuple)
    }
    fn local_port(&self) -> PyResult<u16> {
        let _why = "a string naming .ip() is no finding";
        let _quote = ('"', ".ip()", '\"');
        Ok(self.local()?.port())
    }
}
EOF
mkdir -p "$tmp/at/shapes"
cat > "$tmp/at/shapes/srt.rs" <<'EOF'
type HostPort = (String, u16);
pub(crate) type MaybeHost = Option<HostPort>;
impl PySocket {
    fn split_branch(&self, v6: bool) -> PyAddr {
        let a = self.peer();
        if v6 { crate::util::addr_tuple(a) } else { (a.to_string(), a.port()) }
    }
    fn ufcs(&self) -> PyResult<u16> {
        let a = self.peer();
        Ok(std::net::SocketAddr::ip(&a).is_loopback() as u16)
    }
    fn aliased(&self) -> HostPort {
        let text = self.peer().to_string();
        let (host, port) = text.rsplit_once(':').unwrap();
        (host.to_string(), port.parse().unwrap())
    }
    fn alias_of_alias(&self) -> MaybeHost {
        None
    }
    fn noted(&self) -> PyAddr {
        let note = "see addr_tuple";
        (self.text(note), 0)
    }
}
EOF
cat > "$tmp/at/clean/util.rs" <<'EOF'
pub(crate) fn addr_tuple(addr: std::net::SocketAddr) -> PyAddr {
    (addr.ip().to_string(), addr.port())
}
EOF
cat > "$tmp/at/none/srt.rs" <<'EOF'
impl PySocket {
    fn local_port(&self) -> PyResult<u16> {
        Ok(self.local()?.port())
    }
}
EOF
expect "address tuples: an address taken apart, or returned without the helper, fails" 1 env AT_ROOT="$tmp/at/bypass" bash "$AT"
expect_out "address tuples: the hand-built host is named" "addr.ip().to_string()"
expect_out "address tuples: a one-line signature without the helper" "fn peer_addr"
expect_out "address tuples: a multi-line signature without the helper" "fn local_addr"
expect_out "address tuples: the test hook is not the helper" "fn test_only"
expect_out "address tuples: a name ending in addr_tuple is not the helper" "fn decoy"
expect "address tuples: a hand-built branch, UFCS, an alias and a helper named in a string fail" 1 env AT_ROOT="$tmp/at/shapes" bash "$AT"
expect_out "address tuples: the port read beside a helper call is named" "fn split_branch"
expect_out "address tuples: the UFCS form is named" "std::net::SocketAddr::ip(&a)"
expect_out "address tuples: a return type spelled through an alias" "fn aliased"
expect_out "address tuples: an alias of an alias" "fn alias_of_alias"
expect_out "address tuples: the helper named only in a string is not a call" "fn noted"
expect "address tuples: the helper, util.rs, comments and strings pass" 0 env AT_ROOT="$tmp/at/clean" bash "$AT"
expect "address tuples: no address-returning function fails closed" 1 env AT_ROOT="$tmp/at/none" bash "$AT"

# ---- Python test hook names (scripts/check/python/test-hook-names.sh) ------
# Every name a `py-test-hooks` build registers ends in a suffix the wheel
# check walks for, and the set equals hook_names.py's EXPECTED: a gated
# function or module value without a suffix fails, so does a suffixed one missing from
# EXPECTED, an EXPECTED name nothing registers, a hook cfg the rail cannot
# classify, and a tree with no hook at all.
HN="$DIR/../check/python/test-hook-names.sh"
mkdir -p "$tmp/hn/clean/shells" "$tmp/hn/bad" "$tmp/hn/notcfg" "$tmp/hn/none"
cat > "$tmp/hn/expected.py" <<'EOF'
SUFFIXES = ("_for_test", "_probe", "ForTest")

EXPECTED = (
    "_native._addr_tuple_for_test",
    "_native.shells._slot_held_for_test",
    "_native.shells.Receiver._hold_for_test",
    "_native.rtp._push_release_for_test",
    "_native.webrtc._loopback_viewer_probe",
)
EOF
cat > "$tmp/hn/clean/lib.rs" <<'EOF'
// `#[cfg(feature = "py-test-hooks")]` in a comment is no hook.
fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(util::redact_url_py, m)?)?;
    m.add("__version__", "1")?;
    #[cfg(feature = "py-test-hooks")]
    m.add_function(wrap_pyfunction!(util::addr_tuple_for_test, m)?)?;
    #[cfg(all(feature = "py-test-hooks", feature = "webrtc"))]
    {
        m.add_function(wrap_pyfunction!(server::loopback_viewer_probe, m)?)?;
    }
    Ok(())
}
EOF
cat > "$tmp/hn/clean/util.rs" <<'EOF'
#[pyfunction]
#[pyo3(name = "redact_url")]
pub(crate) fn redact_url_py(url: &str) -> String {
    format!("{} and {{", url)
}

#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_addr_tuple_for_test")]
pub(crate) fn addr_tuple_for_test(host: &str) -> PyResult<PyAddr> {
    let brace = '{';
    Ok((format!("{brace}{host}"), 0))
}

#[cfg(all(feature = "py-test-hooks", feature = "webrtc"))]
#[pyfunction(name = "_loopback_viewer_probe")]
pub(super) fn loopback_viewer_probe<'py>(py: Python<'py>) {}
EOF
cat > "$tmp/hn/clean/shells/mod.rs" <<'EOF'
#[pymethods]
impl PyReceiver {
    fn recv(&self) {}
    #[cfg(feature = "py-test-hooks")]
    #[pyo3(name = "_hold_for_test")]
    fn hold(&self) {}
}

#[cfg(feature = "py-test-hooks")]
#[pyclass(name = "_SlowDropForTest", module = "tstrans.shells")]
pub(crate) struct PySlowDropForTest {
    delay: u64,
}

#[cfg(feature = "py-test-hooks")]
impl PyReceiver {
    pub(crate) fn slot_held(&self) -> bool {
        true
    }
}

#[cfg(feature = "py-test-hooks")]
#[pyfunction]
fn _slot_held_for_test() {}

#[cfg(feature = "py-test-hooks")]
mod probe {
    #[pyfunction]
    #[pyo3(name = "_push_release_for_test")]
    fn release() {}
}
EOF
cp "$tmp/hn/clean/lib.rs" "$tmp/hn/clean/util.rs" "$tmp/hn/bad/"
mkdir -p "$tmp/hn/bad/shells"
cp "$tmp/hn/clean/shells/mod.rs" "$tmp/hn/bad/shells/"
cat >> "$tmp/hn/bad/shells/mod.rs" <<'EOF'

#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_hold_slot")]
fn hold_slot() {}

#[cfg(feature = "py-test-hooks")]
#[pyfunction]
fn _extra_for_test() {}
EOF
plant "$tmp/hn/bad/lib.rs" 'server::loopback_viewer_probe' 'server::other'
cat >> "$tmp/hn/bad/lib.rs" <<'EOF'

fn more(m: &Bound<'_, PyModule>) -> PyResult<()> {
    #[cfg(feature = "py-test-hooks")]
    m.add("_tag_value", 1)?;
    Ok(())
}
EOF
cat > "$tmp/hn/notcfg/lib.rs" <<'EOF'
#[cfg(feature = "py-test-hooks")]
#[pyfunction]
#[pyo3(name = "_addr_tuple_for_test")]
fn addr_tuple_for_test() {}

#[cfg(not(feature = "py-test-hooks"))]
fn stub() {}
EOF
cat > "$tmp/hn/none/lib.rs" <<'EOF'
#[pyfunction]
fn redact_url() {}
EOF
expect "hook names: the registered forms pass" 0 env HN_ROOT="$tmp/hn/clean" HN_EXPECTED="$tmp/hn/expected.py" bash "$HN"
expect_out "hook names: the count" "all 5 test-only names"
expect "hook names: a name without a suffix, or outside EXPECTED, fails" 1 env HN_ROOT="$tmp/hn/bad" HN_EXPECTED="$tmp/hn/expected.py" bash "$HN"
expect_out "hook names: a gated function without a suffix" "_hold_slot"
expect_out "hook names: a suffixed name missing from EXPECTED" "_extra_for_test"
expect_out "hook names: a gated module value set by name" "_tag_value"
expect_out "hook names: a gated wrap of an unknown function" "cannot resolve wrap_pyfunction!(server::other)"
cp -R "$tmp/hn/clean" "$tmp/hn/renamed"
plant "$tmp/hn/renamed/shells/mod.rs" '_push_release_for_test' '_push_released_for_test'
expect "hook names: an EXPECTED name nothing registers fails" 1 env HN_ROOT="$tmp/hn/renamed" HN_EXPECTED="$tmp/hn/expected.py" bash "$HN"
expect_out "hook names: the unregistered EXPECTED name" "_native.rtp._push_release_for_test"
expect "hook names: a hook cfg it cannot classify fails" 1 env HN_ROOT="$tmp/hn/notcfg" HN_EXPECTED="$tmp/hn/expected.py" bash "$HN"
expect_out "hook names: the unclassified cfg is named" "lib.rs:6"
expect "hook names: a tree with no hook fails closed" 1 env HN_ROOT="$tmp/hn/none" HN_EXPECTED="$tmp/hn/expected.py" bash "$HN"

# ---- duplicate test helpers (scripts/check/repo/no-duplicate-test-helpers.sh) ----
# One helper body in two test files is caught (renamed copies too) unless it
# is allowlisted with a reason; a stale row, a row without a reason and an
# empty scan fail; a short body and two copies in one file are not findings.
DTH="$DIR/../check/repo/no-duplicate-test-helpers.sh"
mkdir -p "$tmp/dth/rs/a/tests" "$tmp/dth/rs/b/tests" "$tmp/dth/py/tests" "$tmp/dth/java/src/test" \
         "$tmp/dth/short/x/tests" "$tmp/dth/one/x/tests" "$tmp/dth/none/src"
for d in a b; do cat > "$tmp/dth/rs/$d/tests/t.rs" <<'XEOF'
fn drain(mux: &mut Muxer) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 1316];
    loop {
        let n = mux.pull(&mut buf);
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}
XEOF
done
sed -i 's/^fn drain(/fn drain_all(/' "$tmp/dth/rs/b/tests/t.rs"
for d in a b; do cat > "$tmp/dth/py/tests/test_$d.py" <<'XEOF'
def idr():
    data = bytearray(b"\x00\x00\x00\x01")
    data.append(0x65)
    data.extend(b"\x88" * 8)
    return bytes(data)


def test_other():
    assert True
XEOF
done
for d in A B; do cat > "$tmp/dth/java/src/test/${d}Test.java" <<'XEOF'
class T {
    private static byte[] idr() {
        byte[] b = new byte[8];
        b[3] = 1;
        b[4] = 0x65;
        return b;
    }
}
XEOF
done
for d in a b; do printf 'fn tiny() -> u8 {\n    1\n}\n' > "$tmp/dth/short/x/tests/$d.rs"; done
{ cat "$tmp/dth/rs/a/tests/t.rs"; sed 's/^fn drain(/fn drain2(/' "$tmp/dth/rs/a/tests/t.rs"; } > "$tmp/dth/one/x/tests/t.rs"
printf '%s\t%s\t%s\n' "$tmp/dth/rs/a/tests/t.rs" drain fixture "$tmp/dth/rs/b/tests/t.rs" drain_all fixture > "$tmp/dth/listed.tsv"
{ cat "$tmp/dth/listed.tsv"; printf '%s\t%s\t%s\n' "$tmp/dth/rs/a/tests/t.rs" gone fixture; } > "$tmp/dth/stale.tsv"
printf '%s\t%s\n' "$tmp/dth/rs/a/tests/t.rs" drain > "$tmp/dth/noreason.tsv"
: > "$tmp/dth/empty.tsv"

expect "dup helpers: one Rust body in two test files is caught (renamed copy too)" 1 env DTH_ROOTS="$tmp/dth/rs"    DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: the same two copies, allowlisted, pass"                     0 env DTH_ROOTS="$tmp/dth/rs"    DTH_ALLOWLIST="$tmp/dth/listed.tsv"   bash "$DTH"
expect "dup helpers: a stale allowlist row fails"                                1 env DTH_ROOTS="$tmp/dth/rs"    DTH_ALLOWLIST="$tmp/dth/stale.tsv"    bash "$DTH"
expect "dup helpers: an allowlist row without a reason fails"                    1 env DTH_ROOTS="$tmp/dth/rs"    DTH_ALLOWLIST="$tmp/dth/noreason.tsv" bash "$DTH"
expect "dup helpers: a Python def body in two test files is caught"              1 env DTH_ROOTS="$tmp/dth/py"    DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: a Java private static body in two test files is caught"     1 env DTH_ROOTS="$tmp/dth/java"  DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: a body under the line floor is not a finding"               0 env DTH_ROOTS="$tmp/dth/short" DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: two copies inside ONE file are not a cross-file finding"     0 env DTH_ROOTS="$tmp/dth/one"   DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: a scan that finds no test file fails closed"                1 env DTH_ROOTS="$tmp/dth/none"  DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"

# ---- duplicate test helpers, scan rules and regeneration ----
mkdir -p "$tmp/dth/tf/a/tests" "$tmp/dth/tf/b/tests" "$tmp/dth/cm/a/tests" "$tmp/dth/cm/b/tests" \
         "$tmp/dth/three/a/tests" "$tmp/dth/three/b/tests" "$tmp/dth/three/c/tests" \
         "$tmp/dth/two/a/tests" "$tmp/dth/two/b/tests"
for d in a b; do cat > "$tmp/dth/tf/$d/tests/t.rs" <<'XEOF'
#[test]
fn same_body() {
    let mut out = Vec::new();
    out.push(1u8);
    out.push(2u8);
    assert_eq!(out.len(), 2);
}
XEOF
done
cp "$tmp/dth/rs/a/tests/t.rs" "$tmp/dth/cm/a/tests/t.rs"
sed 's|^    let mut out = Vec::new();|    // a note that only the copy has\n    let mut out = Vec::new();   |' "$tmp/dth/rs/a/tests/t.rs" > "$tmp/dth/cm/b/tests/t.rs"
for d in a b c; do cp "$tmp/dth/rs/a/tests/t.rs" "$tmp/dth/three/$d/tests/t.rs"; done
for d in a b; do cp "$tmp/dth/rs/a/tests/t.rs" "$tmp/dth/two/$d/tests/t.rs"; done
{ for d in a b c; do printf '%s\t%s\t%s\n' "$tmp/dth/three/$d/tests/t.rs" drain fixture; done; } > "$tmp/dth/three.tsv"
env DTH_ROOTS="$tmp/dth/rs" DTH_ALLOWLIST="$tmp/dth/listed.tsv" bash "$DTH" --print-allowlist > "$tmp/dth/printed.tsv"
env DTH_ROOTS="$tmp/dth/rs" DTH_ALLOWLIST="$tmp/dth/empty.tsv"  bash "$DTH" --print-allowlist > "$tmp/dth/printed-new.tsv"

expect "dup helpers: --print-allowlist output, fed back as the allowlist, passes"          0 env DTH_ROOTS="$tmp/dth/rs"    DTH_ALLOWLIST="$tmp/dth/printed.tsv"  bash "$DTH"
expect "dup helpers: --print-allowlist keeps the reason of existing rows"                 0 awk -F'\t' '$3 == "fixture" { n++ } END { exit n == 2 ? 0 : 1 }' "$tmp/dth/printed.tsv"
expect "dup helpers: --print-allowlist leaves new rows without a reason (the rail then fails them)" 1 env DTH_ROOTS="$tmp/dth/rs" DTH_ALLOWLIST="$tmp/dth/printed-new.tsv" bash "$DTH"
expect "dup helpers: identical #[test] bodies in two files are not helpers"               0 env DTH_ROOTS="$tmp/dth/tf"    DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: a copy that only adds a comment line is still a copy"                1 env DTH_ROOTS="$tmp/dth/cm"    DTH_ALLOWLIST="$tmp/dth/empty.tsv"    bash "$DTH"
expect "dup helpers: a three-file group, all listed, passes"                               0 env DTH_ROOTS="$tmp/dth/three" DTH_ALLOWLIST="$tmp/dth/three.tsv"    bash "$DTH"
expect "dup helpers: a three-file group with one file gone leaves a stale row"             1 env DTH_ROOTS="$tmp/dth/two"   DTH_ALLOWLIST="$tmp/dth/three.tsv"    bash "$DTH"

mkdir -p "$tmp/dth/tr/a/tests" "$tmp/dth/tr/b/tests"
cat > "$tmp/dth/tr/a/tests/t.rs" <<'XEOF'
trait Clock {
    fn now(
        &self,
        unit: u8,
    ) -> u8;
}

XEOF
cat "$tmp/dth/rs/a/tests/t.rs" >> "$tmp/dth/tr/a/tests/t.rs"
cp "$tmp/dth/rs/a/tests/t.rs" "$tmp/dth/tr/b/tests/t.rs"
expect "dup helpers: a bodiless multi-line trait declaration does not hide a duplicate after it" 1 env DTH_ROOTS="$tmp/dth/tr" DTH_ALLOWLIST="$tmp/dth/empty.tsv" bash "$DTH"

mkdir -p "$tmp/dth/gen/a/tests" "$tmp/dth/gen/b/tests"
for d in a b; do sed 's/^fn drain(mux: &mut Muxer)/fn drain<R, T>(mux: \&mut Muxer)/' "$tmp/dth/rs/a/tests/t.rs" > "$tmp/dth/gen/$d/tests/t.rs"; done
printf '%s\t%s\t%s\n' "$tmp/dth/gen/a/tests/t.rs" drain fixture "$tmp/dth/gen/b/tests/t.rs" drain fixture > "$tmp/dth/gen.tsv"
expect "dup helpers: a generic helper is listed by its identifier, not its type parameters" 0 env DTH_ROOTS="$tmp/dth/gen" DTH_ALLOWLIST="$tmp/dth/gen.tsv" bash "$DTH"

# ---- doc ABI currency (scripts/check/repo/doc-abi-and-st1910-currency.sh) ----
DAC="$DIR/../check/repo/doc-abi-and-st1910-currency.sh"
d="$tmp/dac"; mkdir -p "$d/bindings/c/core/src" "$d/docs/languages" "$d/docs/reference" "$d/crates"
printf 'pub const TST_ABI_VERSION_MINOR: c_int = 21;\n' > "$d/bindings/c/core/src/lib.rs"
printf '[workspace.package]\nversion = "0.6.0"\n' > "$d/Cargo.toml"
printf '# x\n\nC ABI **0.21** today.\n' > "$d/README.md"
printf '#define TST_ABI_VERSION_MINOR 21\n#define TST_VERSION_MAJOR 0\n#define TST_VERSION_MINOR 6\n#define TST_VERSION_PATCH 0\n' > "$d/docs/languages/c.md"
printf 'ABI minor is **21** today.\n' > "$d/docs/reference/binding-authors.md"
dac() { DOC_ABI_ROOT="$d" bash "$DAC"; }
printf '| `tst-c` | ABI version **0.20** (additive). |\n' > "$d/docs/reference/compatibility.md"
expect "doc ABI: planted stale bold minor fails"  1 dac
printf '| `tst-c` | ABI version 0.20 (additive). |\n' > "$d/docs/reference/compatibility.md"
expect "doc ABI: planted stale plain minor fails" 1 dac
printf '| `tst-c` | ABI version **0.21** (additive). |\n' > "$d/docs/reference/compatibility.md"
expect "doc ABI: current minor passes"            0 dac

# ---- scenario manifest (scripts/check/repo/scenario-manifest.sh) ----
R_SM="$DIR/../check/repo/scenario-manifest.sh"
mkdir -p "$tmp/sm/s"
: > "$tmp/sm/s/in.ts"
printf '{}' > "$tmp/sm/s/g.json"
sm() { SCENARIO_MANIFEST="$tmp/sm/scenarios.toml" bash "$R_SM"; }
cat > "$tmp/sm/scenarios.toml" <<'TOML'
[[scenario]]
id = "a"
kind = "demux"
input = "s/in.ts"
golden = "s/g.json"
features = []
tier = "A"
schema_version = 0
TOML
expect "scenario manifest: valid single-scenario manifest" 0 sm
cat > "$tmp/sm/scenarios.toml" <<'TOML'
[[scenario]]
id = "a"
kind = "demux"
input = "s/in.ts"
golden = "s/g.json"
features = []
tier = "A"
schema_version = 0

[[scenario]]
id = "a"
kind = "roundtrip"
input = "s/in.ts"
golden = "s/g.json"
features = []
tier = "A"
schema_version = 0
TOML
expect "scenario manifest: duplicate id" 1 sm
cat > "$tmp/sm/scenarios.toml" <<'TOML'
[[scenario]]
id = "b"
kind = "badkind"
input = "s/in.ts"
golden = "s/g.json"
features = []
tier = "A"
schema_version = 0
TOML
expect "scenario manifest: unknown kind" 1 sm
cat > "$tmp/sm/scenarios.toml" <<'TOML'
[[scenario]]
id = "c"
kind = "demux"
input = "s/in.ts"
golden = "s/g.json"
features = ["srt", "quic"]
tier = "A"
schema_version = 0
TOML
expect "scenario manifest: unknown feature token" 1 sm
cat > "$tmp/sm/scenarios.toml" <<'TOML'
[[scenario]]
id = "d"
kind = "demux"
input = "s/no-such-input.ts"
golden = "s/g.json"
features = []
tier = "A"
schema_version = 0
TOML
expect "scenario manifest: missing input file" 1 sm
cat > "$tmp/sm/scenarios.toml" <<'TOML'
[[scenario]]
id = "e"
kind = "demux"
input = "s/in.ts"
golden = "s/no-such-golden.json"
features = []
tier = "A"
schema_version = 0
TOML
expect "scenario manifest: missing golden file" 1 sm
# No ids must fail cleanly, not abort the script under `set -euo pipefail`
# when the id grep finds no matches.
printf '# manifest with no scenarios\n' > "$tmp/sm/scenarios.toml"
expect "scenario manifest: manifest with no scenario ids" 1 sm

# ---- surface manifest (scripts/check/repo/surface-manifest.sh) ----
R_SMF="$DIR/../check/repo/surface-manifest.sh"
mkdir -p "$tmp/smf/crates/demo" "$tmp/smf/py" "$tmp/smf/py-empty"
printf 'pub fn demo::a()\npub struct demo::B\n' > "$tmp/smf/crates/demo/public-api.txt"
: > "$tmp/smf/h.h"   # empty C header
# smf_* shell variables are the per-case knobs; the defaults pin an empty
# un-catalogued set (sha256 of no lines).
smf_pyi="$tmp/smf"; smf_count=0; smf_umax="999 999 999"
smf_sha=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
smf() {
    SURFACE_BASELINE_DIR="$tmp/smf/crates" SURFACE_CRATES=demo SURFACE_MANIFEST="$tmp/smf/m.toml" \
    SURFACE_C_HEADER="$tmp/smf/h.h" SURFACE_PYI_DIR="$smf_pyi" SURFACE_BUILT_FEATURES=srt \
    SURFACE_UNAUDITED_COUNT="$smf_count" SURFACE_UNAUDITED_SHA256="$smf_sha" \
    SURFACE_UNAUDITED_CELLS_MAX="$smf_umax" bash "$R_SMF"
}
smf_req() { SURFACE_REQUIRED_PREFIXES="c python" smf; }
smf_row() { # <item> <python cell> <exempt item>
    printf '[[surface]]\nitem = "%s"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:deferred", "python:%s", "java:deferred", "swift:deferred", "kotlin:deferred"]\n[[exempt]]\nitem = "%s"\n' \
        "$1" "$2" "$3" > "$tmp/smf/m.toml"
}
printf '[[exempt]]\nitem = "demo::a"\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: all exempted" 0 smf
printf '[[exempt]]\nitem = "demo::a"\n' > "$tmp/smf/m.toml"
expect "surface manifest: un-catalogued item" 1 smf
# The manifest must parse as TOML: an unterminated string fails even when
# every item is named.
printf '[[exempt]]\nitem = "demo::a"\nreason = "unterminated\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: an unterminated string is not valid TOML" 1 smf
printf '[[exempt]]\nitem = "demo::a"\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
# Five-column sentinels so the expected failure can only come from rule (a).
printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/NO_SUCH_FILE.rs"]\nbindings = ["c:deferred", "python:deferred", "java:deferred", "swift:deferred", "kotlin:deferred"]\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: missing owning test" 1 smf
# A real repo-relative path that exists (tests/coverage/README.md).
printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:nope_sym_xyz", "python:deferred", "java:deferred", "swift:deferred", "kotlin:deferred"]\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: unresolved c symbol" 1 smf
printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:deferred", "python:deferred", "java:deferred", "swift:deferred"]\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: row missing the kotlin column" 1 smf
printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:deferred", "python:n/a", "java:unaudited", "swift:deferred", "kotlin:deferred"]\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: all five columns present as sentinels (:deferred / :n/a / :unaudited)" 0 smf
# SURFACE_REQUIRED_PREFIXES really drives rule (b2): the same two-column row
# that fails under the default set passes when the set is narrowed.
printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:deferred", "python:deferred"]\n[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: a two-column row under the default prefix set" 1 smf
expect "surface manifest: the same row under SURFACE_REQUIRED_PREFIXES='c python'" 0 smf_req
# python: cells resolve by definition. A fake package with one class defined
# in two modules, one module-level function and one unique class.
printf 'class Transport:\n    def send(self, payload: bytes) -> None: ...\n\ndef decode_thing(buf: bytes) -> int: ...\n' > "$tmp/smf/py/udp.pyi"
printf 'class Transport:\n    def send(self, payload: bytes) -> None: ...\n' > "$tmp/smf/py/tcp.pyi"
printf 'class B:\n    count: int\n    def feed(self, buf: bytes) -> None: ...\n\nclass BEvent: ...\n' > "$tmp/smf/py/mpegts.pyi"
smf_pyi="$tmp/smf/py"
smf_row "demo::a" "decode_thing" "demo::B"
expect "surface manifest: python: module-level function, unqualified" 0 smf
smf_row "demo::a" "send" "demo::B"
expect "surface manifest: python: bare method name (the old leaf match resolved it)" 1 smf
smf_row "demo::a" "Transport.send" "demo::B"
expect "surface manifest: python: Class.member defined in two modules, no module given" 1 smf
smf_row "demo::a" "tstrans.udp.Transport.send" "demo::B"
expect "surface manifest: python: module-qualified Class.member" 0 smf
smf_row "demo::a" "tstrans.tcp.decode_thing" "demo::B"
expect "surface manifest: python: defined, but not in the module the cell names" 1 smf
smf_row "demo::a" "B.nope" "demo::B"
expect "surface manifest: python: class exists, member does not" 1 smf
smf_row "demo::a" "B.count" "demo::B"
expect "surface manifest: python: class attribute" 0 smf
smf_row "demo::a" "decode_thing [feature=rist]" "demo::B"
expect "surface manifest: python: unbuilt feature is skipped" 0 smf
smf_row "demo::a" "send [feature=srt]" "demo::B"
expect "surface manifest: python: built feature is resolved" 1 smf
# Owner rule: demo::B::x is a member of B, and B has a Python class.
printf 'pub fn demo::a()\npub fn demo::B::x()\n' > "$tmp/smf/crates/demo/public-api.txt"
smf_row "demo::B::x" "decode_thing" "demo::a"
expect "surface manifest: python: a real function that is not the owner class's member" 1 smf
smf_row "demo::B::x" "BEvent" "demo::a"
expect "surface manifest: python: a real class that is not the owner class" 1 smf
smf_row "demo::B::x" "B.feed" "demo::a"
expect "surface manifest: python: the owner class's member" 0 smf
smf_row "demo::B::x" "B" "demo::a"
expect "surface manifest: python: the owner class itself" 0 smf
# An EMPTY definition index resolves nothing: a package directory with no
# .pyi/.py in it (a moved tree, a wrong SURFACE_PYI_DIR) must fail every
# python: cell that names a symbol; only sentinel cells survive it.
smf_pyi="$tmp/smf/py-empty"
smf_row "demo::a" "no_such_function" "demo::B::x"
expect "surface manifest: python: a named symbol against an empty definition index" 1 smf
smf_row "demo::a" "deferred" "demo::B::x"
expect "surface manifest: python: sentinel cells against an empty definition index" 0 smf
# Rule (c) pins the un-catalogued SET, not only its size: the pinned set
# passes, and the same count with a different item (one gone, one new) fails
# on the digest.
printf 'pub fn demo::a()\npub struct demo::B\n' > "$tmp/smf/crates/demo/public-api.txt"
smf_count=1; smf_sha=4b00f8db406822b96eeba4fc4cff6c67f0df4cc48602125672ed68077e174a47
printf '[[exempt]]\nitem = "demo::a"\n' > "$tmp/smf/m.toml"
expect "surface manifest: closure: the pinned un-catalogued set {demo::B}" 0 smf
printf '[[exempt]]\nitem = "demo::B"\n' > "$tmp/smf/m.toml"
expect "surface manifest: closure: same count, different item" 1 smf
smf_count=0; smf_sha=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
# An item key followed by an inline comment still names its item.
printf '[[exempt]]\nitem = "demo::a" # kept\n[[exempt]]\nitem = "demo::B" # kept\n' > "$tmp/smf/m.toml"
expect "surface manifest: closure: item keys with trailing inline comments" 0 smf

# `unaudited` is frozen per column: SURFACE_UNAUDITED_CELLS_MAX is "c python
# java", and a column whose count of :unaudited cells rises above its maximum fails.
smf_row_cells() { # <c cell> <python cell> <java cell>
    printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:%s", "python:%s", "java:%s", "swift:deferred", "kotlin:deferred"]\n[[exempt]]\nitem = "demo::B"\n' \
        "$1" "$2" "$3" > "$tmp/smf/m.toml"
}
smf_pyi="$tmp/smf"
smf_row_cells deferred deferred unaudited
smf_umax="0 0 0"
expect "surface manifest: a java :unaudited cell above its column maximum" 1 smf
smf_umax="0 0 1"
expect "surface manifest: a java :unaudited cell at its column maximum" 0 smf
smf_umax="999 999 999"
# A reason can follow the sentinel: deferred(reason) and n/a(reason) resolve.
smf_row_cells "deferred(the C ABI has no twin yet)" "n/a(Python hands the numbers over as a dict)" "deferred(java record is hand-written)"
expect "surface manifest: sentinel cells that carry a reason" 0 smf
# A derive leaf without a row passes through an [[exempt_rule]]; one that
# no rule matches still counts as un-catalogued.
printf 'pub fn demo::a()\npub fn demo::B::clone(&self) -> demo::B\npub fn demo::B::frob(&self)\n' > "$tmp/smf/crates/demo/public-api.txt"
printf '[[exempt_rule]]\nitem_regex = %s\nreason = "derived trait method"\n[[exempt]]\nitem = "demo::a"\n' "'::(clone|eq|fmt)\$'" > "$tmp/smf/m.toml"
smf_count=1; smf_sha=$(printf 'demo::B::frob\n' | sha256sum | cut -d' ' -f1)
expect "surface manifest: a derive leaf without a row passes through the rule" 0 smf
printf '[[exempt]]\nitem = "demo::a"\n' > "$tmp/smf/m.toml"
expect "surface manifest: without the rule the derive leaf is un-catalogued" 1 smf
smf_count=0; smf_sha=e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
printf 'pub fn demo::a()\npub struct demo::B\n' > "$tmp/smf/crates/demo/public-api.txt"
# Binding cells resolve exactly. A c: cell is a whole word of the header, so a
# prefix of a real function does not resolve. A java: cell names a class file
# under its package directory and a member that is a whole word of it.
smf_row_cells2() { # <c cell> <java cell>
    printf '[[surface]]\nitem = "demo::a"\nowning_tests = ["tests/coverage/README.md"]\nbindings = ["c:%s", "python:deferred", "java:%s", "swift:deferred", "kotlin:deferred"]\n[[exempt]]\nitem = "demo::B"\n' \
        "$1" "$2" > "$tmp/smf/m.toml"
}
smf_j() { SURFACE_JAVA_DIR="$tmp/smf/java" smf; }
mkdir -p "$tmp/smf/java/org/tstrans/io"
printf 'package org.tstrans.io;\npublic final class Io {\n    public static final class Options { public int depth; }\n    public static Object parseFile(String p) { return null; }\n}\n' > "$tmp/smf/java/org/tstrans/io/Io.java"
printf 'int tst_demuxer_new(void);\n' > "$tmp/smf/h.h"
smf_row_cells2 tst_demuxer_new org.tstrans.io.Io.parseFile
expect "surface manifest: c: a whole header word, java: Class.member" 0 smf_j
smf_row_cells2 deferred org.tstrans.io.Io
expect "surface manifest: java: the class itself" 0 smf_j
smf_row_cells2 deferred org.tstrans.io.Io.Options.depth
expect "surface manifest: java: a nested class's member" 0 smf_j
smf_row_cells2 deferred org.tstrans.io.parseFile
expect "surface manifest: java: a member without its class" 1 smf_j
expect_out "surface manifest: java no class" "FAIL: java symbol unresolved: org.tstrans.io.parseFile"
smf_row_cells2 deferred org.tstrans.io.Io.parse
expect "surface manifest: java: a member that is only a prefix of a real one" 1 smf_j
smf_row_cells2 deferred tstrans.io.Io
expect "surface manifest: java: a cell outside org.tstrans" 1 smf_j
# A cell component is literal text: never a pathname glob (a `*` run from a
# directory holding a file named `Io` must not become `Io`) and never a regex.
mkdir -p "$tmp/smf/globcwd"; : > "$tmp/smf/globcwd/Io"
smf_row_cells2 deferred 'org.tstrans.io.*'
smf_j_glob() { (cd "$tmp/smf/globcwd" && smf_j); }
expect "surface manifest: java: a glob component is not expanded" 1 smf_j_glob
smf_row_cells2 deferred 'org.tstrans.io.Io.p[a-z]rseFile'
expect "surface manifest: java: a component is not a regex" 1 smf_j
smf_row_cells2 tst_demux deferred
expect "surface manifest: c: a prefix of a real function" 1 smf_j
expect_out "surface manifest: c prefix" "FAIL: c symbol unresolved: tst_demux"
: > "$tmp/smf/h.h"
# Feature tags are a closed vocabulary: an unknown tag fails instead of
# skipping as "not built".
smf_pyi="$tmp/smf/py"
smf_row "demo::a" "decode_thing [feature=srtt]" "demo::B"
expect "surface manifest: an unknown feature tag" 1 smf
expect_out "surface manifest: unknown tag" "FAIL: unknown feature tag srtt in python:decode_thing [feature=srtt]"
smf_row "demo::a" "decode_thing [feature=webrtc]" "demo::B"
expect "surface manifest: a known but unbuilt feature tag is skipped" 0 smf
smf_pyi="$tmp/smf"

# ---- platform capabilities (scripts/check/repo/platform-capabilities.sh) ----
R_PC="$DIR/../check/repo/platform-capabilities.sh"
mkdir -p "$tmp/pc/crates/demo/tests"
printf '#![cfg(not(target_os = "windows"))]\n#[test]\nfn a(){}\n' > "$tmp/pc/crates/demo/tests/g.rs"
# All three overrides point at the temp tree so the enumerator strips $tmp/pc
# as the root prefix and every file reference resolves inside it.
pc() { PLATCAP_SCAN_DIRS="$tmp/pc/crates" PLATCAP_FILE="$tmp/pc/m.toml" PLATCAP_ROOT="$tmp/pc" bash "$R_PC"; }
printf '[[platform_skip]]\nfile = "crates/demo/tests/g.rs"\nplatform = "windows-msvc"\ncapability = "x"\nclass = "gap"\n' > "$tmp/pc/m.toml"
expect "platform capabilities: synced gate" 0 pc
: > "$tmp/pc/m.toml"
expect "platform capabilities: unlisted gate" 1 pc
printf '[[platform_skip]]\nfile = "crates/demo/tests/ghost.rs"\nplatform = "windows-msvc"\ncapability = "x"\nclass = "gap"\n' > "$tmp/pc/m.toml"
expect "platform capabilities: stale entry" 1 pc
printf '[[platform_skip]]\nfile = "crates/demo/tests/g.rs"\nplatform = "windows-msvc"\ncapability = "x"\nclass = "blocked_bug"\nexpires_after = "2000-01-01"\n' > "$tmp/pc/m.toml"
expect "platform capabilities: expired blocked_bug" 1 pc
printf '[[platform_skip]]\nfile = "crates/demo/tests/g.rs"\nplatform = "windows-msvc"\ncapability = "x"\nclass = "gap"\n[[capability]]\nplatform = "macos-arm64"\nstatus = "A-soft"\nsoft_until = "2000-01-01"\n' > "$tmp/pc/m.toml"
expect "platform capabilities: lapsed A-soft" 1 pc

# ---- skip ledger (scripts/check/repo/skip-ledger-sync.sh) ----
R_SL="$DIR/../check/repo/skip-ledger-sync.sh"
mkdir -p "$tmp/sl/crates/demo/tests"
printf '#[test]\n#[ignore = "x"]\nfn alpha() {}\n' > "$tmp/sl/crates/demo/tests/a.rs"
sl() { SKIP_SCAN_DIRS="$tmp/sl/crates" SKIP_LEDGER_FILE="$tmp/sl/ledger.toml" bash "$R_SL"; }
printf '[[skip]]\ntest = "alpha"\nclass = "diagnostic"\n' > "$tmp/sl/ledger.toml"
expect "skip ledger: synced ledger" 0 sl
: > "$tmp/sl/ledger.toml"
expect "skip ledger: unledgered #[ignore]" 1 sl
printf '[[skip]]\ntest = "alpha"\nclass = "diagnostic"\n[[skip]]\ntest = "ghost"\nclass = "diagnostic"\n' > "$tmp/sl/ledger.toml"
expect "skip ledger: stale ledger entry" 1 sl
printf '[[skip]]\ntest = "alpha"\nclass = "diagnostic"\n[[skip]]\ntest = "ghost"\nclass = "blocked_bug"\nresolved = "2026-01-01"\n' > "$tmp/sl/ledger.toml"
expect "skip ledger: resolved history entry" 0 sl
printf '[[skip]]\ntest = "alpha"\nclass = "placeholder"\nexpires_after = "2000-01-01"\n' > "$tmp/sl/ledger.toml"
expect "skip ledger: expired placeholder" 1 sl

# ---- release version consistency (scripts/check/repo/release-version-consistency.sh) ----
R_RVC="$DIR/../check/repo/release-version-consistency.sh"
mkdir -p "$tmp/rvc"
rvc_fixtures() { # <version>
    local ver="$1" maj rest min pat
    maj="${ver%%.*}"; rest="${ver#*.}"; min="${rest%%.*}"; pat="${rest#*.}"
    # A real three-member workspace: the rail reads the resolved packages with
    # `cargo metadata`, so the manifests are the fixtures.
    rm -rf "$tmp/rvc/ws"; mkdir -p "$tmp/rvc/ws/core/src" "$tmp/rvc/ws/pipe/src" "$tmp/rvc/ws/mbed/src"
    printf '[workspace]\nresolver = "2"\nmembers = ["core", "pipe", "mbed"]\n\n[workspace.package]\nversion      = "%s"\n' "$ver" > "$tmp/rvc/ws/Cargo.toml"
    printf '[package]\nname = "tst-core"\nversion.workspace = true\n' > "$tmp/rvc/ws/core/Cargo.toml"
    printf '[package]\nname = "tst-pipeline"\nversion.workspace = true\n\n[dependencies]\ntst-core = { path = "../core", version = "%s" }\n\n[dev-dependencies]\ntst-core = { path = "../core" }\n' "$ver" > "$tmp/rvc/ws/pipe/Cargo.toml"
    printf '[package]\nname = "tstrans-mbedtls-src"\nversion = "%s+3.6.7"\n' "$ver" > "$tmp/rvc/ws/mbed/Cargo.toml"
    : > "$tmp/rvc/ws/core/src/lib.rs"; : > "$tmp/rvc/ws/pipe/src/lib.rs"; : > "$tmp/rvc/ws/mbed/src/lib.rs"
    printf '[project]\nname    = "tstrans"\nversion = "%s"\n' "$ver" > "$tmp/rvc/pyproject.toml"
    printf '[package]\nname    = "tst-py"\nversion = "%s"\n' "$ver" > "$tmp/rvc/py-cargo.toml"
    # An ABI line proves the TST_VERSION_ anchor skips TST_ABI_VERSION_.
    {
        printf 'pub const TST_VERSION_MAJOR: crate::c_types::c_int = %s;\n' "$maj"
        printf 'pub const TST_VERSION_MINOR: crate::c_types::c_int = %s;\n' "$min"
        printf 'pub const TST_VERSION_PATCH: crate::c_types::c_int = %s;\n' "$pat"
        printf 'pub const TST_ABI_VERSION_MINOR: crate::c_types::c_int = 13;\n'
    } > "$tmp/rvc/lib.rs"
    {
        printf '#define TST_ABI_VERSION_MINOR 13\n'
        printf '#define TST_VERSION_MAJOR %s\n' "$maj"
        printf '#define TST_VERSION_MINOR %s\n' "$min"
        printf '#define TST_VERSION_PATCH %s\n' "$pat"
    } > "$tmp/rvc/tstrans.h"
    printf '    assert tstrans.__version__ == "%s"\n' "$ver" > "$tmp/rvc/test_version.py"
}
rvc() {
    RVC_CARGO_TOML="$tmp/rvc/ws/Cargo.toml" RVC_WORKSPACE="$tmp/rvc/ws" RVC_PYPROJECT="$tmp/rvc/pyproject.toml" \
    RVC_PY_CARGO="$tmp/rvc/py-cargo.toml" RVC_C_LIB="$tmp/rvc/lib.rs" \
    RVC_C_HEADER="$tmp/rvc/tstrans.h" RVC_PY_TEST="$tmp/rvc/test_version.py" \
    GITHUB_REF_NAME="${rvc_ref_name-}" bash "$R_RVC" "$@"
}
# rvc_ref <ref_type|-> <ref_name>: run the rail as that ref; "-" leaves GITHUB_REF_TYPE unset.
rvc_ref() {
    rvc_ref_name="$2"
    if [ "$1" = "-" ]; then unset GITHUB_REF_TYPE; else export GITHUB_REF_TYPE="$1"; fi
    rvc; local rc=$?
    unset GITHUB_REF_TYPE rvc_ref_name
    return $rc
}
rvc_fixtures "0.2.0"
expect "release version: all sources consistent" 0 rvc
printf '    assert tstrans.__version__ == "0.1.0"\n' > "$tmp/rvc/test_version.py"
expect "release version: one source flipped to 0.1.0" 1 rvc
rvc_fixtures "0.2.0"
expect "release version: expected arg 0.2.0 matches" 0 rvc 0.2.0
expect "release version: expected arg 9.9.9 mismatches" 1 rvc 9.9.9
rvc_fixtures "0.2.0"
printf '[package]\nname = "tst-pipeline"\nversion.workspace = true\n\n[dependencies]\ntst-core = { path = "../core", version = "0.1.0" }\n' > "$tmp/rvc/ws/pipe/Cargo.toml"
expect "release version: internal dep version key flipped to 0.1.0" 1 rvc
expect_out "release version: internal dep version key flipped to 0.1.0" "tst-pipeline"
rvc_fixtures "0.2.0"
printf '[package]\nname = "tst-pipeline"\nversion.workspace = true\n\n[dependencies]\ntst-core = { version = "0.1.0", path = "../core" }\n' > "$tmp/rvc/ws/pipe/Cargo.toml"
expect "release version: a stale pin written version-before-path" 1 rvc
rvc_fixtures "0.2.0"
printf '[package]\nname = "tst-pipeline"\nversion.workspace = true\n\n[dependencies.tst-core]\npath = "../core"\nversion = "0.1.0"\n' > "$tmp/rvc/ws/pipe/Cargo.toml"
expect "release version: a stale pin written as a dependency table" 1 rvc
rvc_fixtures "0.2.0"
printf '[package]\nname = "tst-pipeline"\nversion.workspace = true\n\n[dependencies.tst-core]\npath = "../core"\nversion = "=0.2.0"\n' > "$tmp/rvc/ws/pipe/Cargo.toml"
expect "release version: an exact pin at the workspace version passes" 0 rvc
rvc_fixtures "0.2.0"
printf '[package]\nname = "tst-core"\nversion = "0.1.0"\n' > "$tmp/rvc/ws/core/Cargo.toml"
expect "release version: a package with an explicit stale version" 1 rvc
expect_out "release version: a package with an explicit stale version" "tst-core"
rvc_fixtures "0.2.0"
printf '[package]\nname = "tstrans-mbedtls-src"\nversion = "0.1.0+3.6.7"\n' > "$tmp/rvc/ws/mbed/Cargo.toml"
expect "release version: a stale mbedtls-src version" 1 rvc
rvc_fixtures "0.2.0"
expect "release version: internal dep version key restored" 0 rvc
rvc_no_cargo() { # the rail with a PATH that holds bash and jq but no cargo
    local nb="$tmp/rvc/nocargo"; mkdir -p "$nb"
    ln -sf "$(command -v jq)" "$nb/jq"; ln -sf "$(command -v bash)" "$nb/bash"
    for t in dirname grep sed head cat python3; do ln -sf "$(command -v $t)" "$nb/$t"; done
    PATH="$nb" rvc
}
expect "release version: no cargo on PATH fails" 1 rvc_no_cargo
expect_out "release version: no cargo on PATH fails" "cargo not found on PATH"
expect "release version: tag v0.2.0 matches" 0 rvc_ref tag v0.2.0
expect_out "release version: tag v0.2.0 matches" "OK"
expect "release version: tag vnext is refused" 1 rvc_ref tag vnext
expect_out "release version: tag vnext is refused" "not vMAJOR.MINOR.PATCH"
expect "release version: tag v0.2.0-rc1 is refused" 1 rvc_ref tag v0.2.0-rc1
expect_out "release version: tag v0.2.0-rc1 is refused" "not vMAJOR.MINOR.PATCH"
expect "release version: tag v-test is refused" 1 rvc_ref tag v-test
expect "release version: tag v9.9.9 mismatches the sources" 1 rvc_ref tag v9.9.9
expect_out "release version: tag v9.9.9 mismatches the sources" "does not match"
expect "release version: a branch named vendor-bump is not a tag" 0 rvc_ref branch vendor-bump
expect "release version: a branch named v0.2.0-fix is not a tag" 0 rvc_ref branch v0.2.0-fix
expect "release version: unset ref type, v0.2.0-rc1 is refused" 1 rvc_ref - v0.2.0-rc1
expect "release version: unset ref type, v0.2.0 matches" 0 rvc_ref - v0.2.0

# ---- a (BREAKING) CHANGELOG section needs a version that can carry it ----
# (scripts/check/repo/changelog-breaking-version.sh)
R_CBV="$DIR/../check/repo/changelog-breaking-version.sh"
mkdir -p "$tmp/cbv"
# cbv_log <workspace version> : the CHANGELOG on stdin; writes the rail's two
# inputs under $tmp/cbv. A [package] version before the workspace one is never
# the version read.
cbv_log() {
    printf '[package]\nversion = "9.9.9"\n\n[workspace.package]\nversion      = "%s"\n' "$1" > "$tmp/cbv/Cargo.toml"
    cat > "$tmp/cbv/CHANGELOG.md"
}
cbv() { CBV_CHANGELOG="$tmp/cbv/CHANGELOG.md" CBV_CARGO_TOML="$tmp/cbv/Cargo.toml" bash "$R_CBV"; }
CBV_TAIL='
---

## [0.10.0] — 2026-11-12

### Changed — tst-core (BREAKING)

- an old break

## [0.9.0] — 2026-10-28
'
MARK='<!-- TODO(release): set the release date -->'

# Between a release and the next sweep.
cbv_log 0.10.0 <<EOF
## [Unreleased]
$CBV_TAIL
EOF
expect "changelog version: an empty Unreleased section passes" 0 cbv
cbv_log 0.10.0 <<EOF
## [Unreleased]

### Changed — tst-core

- faster
$CBV_TAIL
EOF
expect "changelog version: entries that break nothing need no number" 0 cbv

# The mistake the rail exists for: a break with no number, or under a patch number.
cbv_log 0.10.0 <<EOF
## [Unreleased]

### Fixed — tst-core

- a fix

### Removed — tst-srt, tst-py (BREAKING)

- the aliases
$CBV_TAIL
EOF
expect "changelog version: a BREAKING section without a Next release line fails" 1 cbv
expect_out "changelog version: the failure names the heading" "Removed — tst-srt, tst-py (BREAKING)"
expect_out "changelog version: the failure says what to write" "Next release: 0.11.0"
cbv_log 0.10.0 <<EOF
## [Unreleased]

Next release: 0.10.1

### Removed — tst-srt (BREAKING)

- the aliases
$CBV_TAIL
EOF
expect "changelog version: a BREAKING section under a patch number fails" 1 cbv
expect_out "changelog version: the failure names the line" "0.10.1 stays in the 0.10 line of 0.10.0"
cbv_log 0.10.0 <<EOF
## [Unreleased]

Next release: 0.11.0

### Removed — tst-srt (BREAKING)

- the aliases
$CBV_TAIL
EOF
expect "changelog version: a BREAKING section under a new minor passes" 0 cbv
expect_out "changelog version: the pass names the numbers" "previous release 0.10.0, next release 0.11.0, workspace 0.10.0"
cbv_log 0.11.0 <<EOF
## [Unreleased]

Next release: 0.11.0

### Removed — tst-srt (BREAKING)

- the aliases
$CBV_TAIL
EOF
expect "changelog version: the workspace may already carry the next number" 0 cbv
cbv_log 0.12.0 <<EOF
## [Unreleased]

Next release: 0.11.0
$CBV_TAIL
EOF
expect "changelog version: a workspace version that is neither number fails" 1 cbv
expect_out "changelog version: the failure names the workspace version" "workspace version is 0.12.0"
cbv_log 0.9.0 <<EOF
## [Unreleased]
$CBV_TAIL
EOF
expect "changelog version: a workspace version behind the previous release fails" 1 cbv
for word in breaking Breaking "breaking, pre-1.0"; do
cbv_log 0.10.0 <<EOF
## [Unreleased]

### Removed — tst-srt ($word)

- the aliases
$CBV_TAIL
EOF
expect "changelog version: a '($word)' heading is a breaking section too" 1 cbv
done
# A heading quoted in a fenced code block is an example, not a section.
cbv_log 0.10.0 <<EOF
## [Unreleased]

### Changed — release tooling

- The rail reads headings like these:

  \`\`\`markdown
  ## [1.2.3]
  Next release: 0.10.0
  ### Removed — tst-srt (BREAKING)
  \`\`\`

~~~~
## [Unreleased]
\`\`\`
~~~
### Removed — tst-core (BREAKING)
~~~~
$CBV_TAIL
EOF
expect "changelog version: headings inside a fenced code block are not read" 0 cbv

# The line itself.
cbv_log 0.10.0 <<EOF
## [Unreleased]

Next release: 0.10.1

### Fixed — tst-core

- a fix
$CBV_TAIL
EOF
expect "changelog version: a patch number without breaks passes" 0 cbv
cbv_log 0.10.0 <<EOF
## [Unreleased]

Next release: 0.10.0
$CBV_TAIL
EOF
expect "changelog version: a line left at the released number fails" 1 cbv
expect_out "changelog version: the stale line is named" "not above the previous release 0.10.0"
for bad in 0.11 v0.11.0 0.11.0-rc1 soon; do
cbv_log 0.10.0 <<EOF
## [Unreleased]

Next release: $bad
$CBV_TAIL
EOF
expect "changelog version: 'Next release: $bad' is not a version" 1 cbv
done
cbv_log 0.10.0 <<EOF
## [Unreleased]

Next release: 0.11.0

Next release: 0.12.0
$CBV_TAIL
EOF
expect "changelog version: two Next release lines fail" 1 cbv
cbv_log 0.10.0 <<EOF
## [Unreleased]

### Fixed — tst-core

- a fix

Next release: 0.11.0
$CBV_TAIL
EOF
expect "changelog version: the line belongs directly under the heading" 1 cbv
cbv_log 0.10.0 <<EOF
## [Unreleased]
$(printf '%s' "$CBV_TAIL" | sed 's/^- an old break$/Next release: 0.11.0/')
EOF
expect "changelog version: a Next release line in a released section fails" 1 cbv

# Release preparation: the retitled section still carries its date marker.
cbv_prep() { # <workspace> <section version> <Unreleased body> <extra line in the section>
    cbv_log "$1" <<EOF
## [Unreleased]
$3

---

## [$2] — 2026-12-01
$MARK
$4

### Removed — tst-srt (BREAKING)

- the aliases
$CBV_TAIL
EOF
}
cbv_prep 0.11.0 0.11.0 "" ""
expect "changelog version: a release in preparation under a new minor passes" 0 cbv
# The generated Known issues block (scripts/gen/known-issues.sh) sits under the stub and the
# section in preparation: the rail reads neither its heading nor its markers.
KI_BLOCK='<!-- BEGIN GENERATED by scripts/gen/known-issues.sh; do not edit -->
### Known issues

- A limit. A workaround.
<!-- END GENERATED by scripts/gen/known-issues.sh -->'
cbv_prep 0.11.0 0.11.0 "" "$KI_BLOCK"
expect "changelog version: a Known issues block in a release in preparation passes" 0 cbv
cbv_prep 0.11.0 0.11.0 "$KI_BLOCK" ""
expect "changelog version: a Known issues block under Unreleased passes" 0 cbv
cbv_prep 0.10.1 0.10.1 "" ""
expect "changelog version: a release in preparation with breaks under a patch number fails" 1 cbv
expect_out "changelog version: the failure names both versions" "0.10.1 stays in the 0.10 line of 0.10.0"
cbv_prep 0.10.0 0.11.0 "" ""
expect "changelog version: a retitled section without the version sweep fails" 1 cbv
expect_out "changelog version: the sweep is named" "workspace version is 0.10.0"
cbv_prep 0.11.0 0.11.0 "" "Next release: 0.11.0"
expect "changelog version: a Next release line left in the retitled section fails" 1 cbv
cbv_prep 0.11.0 0.11.0 "
Next release: 0.11.0" ""
expect "changelog version: a Next release line left above the retitled section fails" 1 cbv
expect_out "changelog version: it is not above the section below" "not above the previous release 0.11.0"
cbv_prep 0.11.0 0.11.0 "
Next release: 0.11.1

### Changed — tst-core (BREAKING)

- one more" ""
expect "changelog version: a break after the freeze needs a minor above the one in preparation" 1 cbv
cbv_prep 0.11.0 0.11.0 "
Next release: 0.12.0

### Changed — tst-core (BREAKING)

- one more" ""
expect "changelog version: ... and passes with it" 0 cbv
cbv_prep 0.9.5 0.9.5 "" ""
expect "changelog version: a release in preparation below the previous release fails" 1 cbv
cbv_log 0.11.0 <<EOF
## [0.11.0] — 2026-12-01
$MARK

### Removed — tst-srt (BREAKING)

- the aliases
$CBV_TAIL
EOF
expect "changelog version: a retitled top section without an Unreleased stub is judged the same" 0 cbv
cbv_log 0.11.0 <<EOF
## [Unreleased]

---

## [0.11.0] — 2026-12-01
$MARK

---

## [0.10.0] — 2026-11-12
$MARK

## [0.9.0] — 2026-10-28
EOF
expect "changelog version: two sections in preparation fail" 1 cbv

# A release retitled with its date at once never holds the marker: the newest
# released section is held to the one below it all the same.
cbv_dated() { # <version, also the workspace's> <heading suffix>
    cbv_log "$1" <<EOF
## [Unreleased]

---

## [$1] — 2026-12-01

### Removed — tst-srt$2

- the aliases
$CBV_TAIL
EOF
}
cbv_dated 0.10.1 " (BREAKING)"
expect "changelog version: a dated release with breaks under a patch number fails" 1 cbv
expect_out "changelog version: the failure names the dated section" "the newest release [0.10.1]"
expect_out "changelog version: the failure names both versions" "0.10.1 stays in the 0.10 line of 0.10.0"
cbv_dated 0.11.0 " (BREAKING)"
expect "changelog version: a dated release with breaks under a new minor passes" 0 cbv
cbv_dated 0.10.1 ""
expect "changelog version: a dated patch release without breaks passes" 0 cbv
cbv_dated 0.9.5 ""
expect "changelog version: a dated release below the one before it fails" 1 cbv

# From 1.0 a break needs a new major; 1.0 itself is a new line after 0.x.
cbv_major() { # <workspace> <next> : previous release 1.2.0
    cbv_log "$1" <<EOF
## [Unreleased]

Next release: $2

### Removed — tst-core (BREAKING)

- gone

## [1.2.0] — 2027-03-01
EOF
}
cbv_major 1.2.0 1.3.0
expect "changelog version: from 1.0 a break under a new minor fails" 1 cbv
expect_out "changelog version: the failure asks for a major" "Next release: 2.0.0"
cbv_major 1.2.0 2.0.0
expect "changelog version: from 1.0 a break under a new major passes" 0 cbv
cbv_log 0.12.0 <<EOF
## [Unreleased]

Next release: 1.0.0

### Removed — tst-core (BREAKING)

- gone

## [0.12.0] — 2027-01-01
EOF
expect "changelog version: 1.0.0 after 0.12.0 may carry breaks" 0 cbv

# Inputs that cannot be read fail.
cbv_log 0.10.0 <<EOF
## [Unreleased]

### Changed — tst-core

- first
EOF
expect "changelog version: a CHANGELOG without a released section fails" 1 cbv
cbv_log 0.10.0 <<EOF
## [Unreleased]

## [0.10.0]

## [0.9.0] — 2026-10-28
EOF
expect "changelog version: a version heading without its date fails" 1 cbv
cbv_log 0.10.0 <<EOF
## [Unreleased]
$CBV_TAIL
EOF
printf '[workspace.package]\nedition = "2024"\n' > "$tmp/cbv/Cargo.toml"
expect "changelog version: a Cargo.toml without the workspace version fails" 1 cbv
rm "$tmp/cbv/CHANGELOG.md"
expect "changelog version: a missing CHANGELOG fails" 1 cbv
expect "changelog version: the committed CHANGELOG passes" 0 bash "$R_CBV"

# ---- ci-run-select (scripts/ci/ci-run-select.jq) ----
CIS="$DIR/../ci/ci-run-select.jq"
mkdir -p "$tmp/ci"
run() { # <id> <event> <created_at> <status> <conclusion>
    printf '{"id":%s,"event":"%s","created_at":"%s","status":"%s","conclusion":%s,"html_url":"u/%s","run_attempt":1,"head_sha":"abc"}' "$1" "$2" "$3" "$4" "$5" "$1"
}
page() { printf '{"workflow_runs":[%s]}\n' "$(IFS=,; echo "$*")"; }
page "$(run 1 push 2026-11-01T10:00:00Z completed '"failure"')" "$(run 2 pull_request 2026-11-01T11:00:00Z completed '"success"')" > "$tmp/ci/pr-newer.json"
page "$(run 1 push 2026-11-01T10:00:00Z completed '"failure"')" "$(run 3 push 2026-11-01T12:00:00Z completed '"success"')" > "$tmp/ci/push-newer.json"
page "$(run 4 push 2026-11-01T10:00:00Z completed '"failure"')" "$(run 5 push 2026-11-01T10:00:00Z completed '"success"')" > "$tmp/ci/tie.json"
page "$(run 1 push 2026-11-01T10:00:00Z completed '"failure"')" "$(run 6 workflow_dispatch 2026-11-01T13:00:00Z completed '"success"')" > "$tmp/ci/dispatch.json"
page "$(run 2 pull_request 2026-11-01T11:00:00Z completed '"success"')" > "$tmp/ci/only-pr.json"
page "$(run 1 push 2026-11-01T10:00:00Z completed '"success"')" "$(run 7 push 2026-11-01T14:00:00Z in_progress null)" > "$tmp/ci/running.json"
cis() { jq -r -f "$CIS" --arg allow_pr "$1" "$tmp/ci/$2.json" | jq -r "$3"; }
cis_row() { # <desc> <allow_pr> <page> <jq expr> <want>
    expect "$1" 0 cis "$2" "$3" "$4"; expect_out "$1" "$5"
}
cis_row "ci-run-select: a newer pull_request success does not displace an older push failure (id)" false pr-newer .run_id 1
cis_row "ci-run-select: a newer pull_request success does not displace an older push failure (conclusion)" false pr-newer .conclusion failure
cis_row "ci-run-select: a newer push run wins" false push-newer .run_id 3
cis_row "ci-run-select: equal created_at, the higher id wins" false tie .run_id 5
cis_row "ci-run-select: a workflow_dispatch run is eligible" false dispatch .run_id 6
cis_row "ci-run-select: no eligible run reads missing" false only-pr .conclusion missing
cis_row "ci-run-select: no eligible run has a null run_id" false only-pr .run_id null
cis_row "ci-run-select: allow_pr true admits the pull_request run" true only-pr .run_id 2
cis_row "ci-run-select: newest in progress (run)" false running .run_id 7
cis_row "ci-run-select: newest in progress (status)" false running .status in_progress

# ---- roster (scripts/lib/roster.sh) + roster-sync (scripts/check/repo/roster-sync.sh) ----
ROSTER="$DIR/../lib/roster.sh"; RSYNC="$DIR/../check/repo/roster-sync.sh"
mkdir -p "$tmp/ro"
printf '{"workspace_root":"%s","workspace_members":[],"packages":[]}\n' "$tmp/ro" > "$tmp/ro/empty.json"
expect "roster: metadata with no members fails closed" 1 env ROSTER_ROOT="$tmp/ro" ROSTER_METADATA="$tmp/ro/empty.json" bash "$ROSTER" members
expect "roster: an unknown list name fails"             1 bash "$ROSTER" no-such-list
REPO="$(cd "$DIR/../.." && pwd)"
# One cargo metadata call, shared by every roster-sync row below.
(cd "$REPO" && cargo metadata --no-deps --format-version 1) > "$tmp/ro/meta.json"
rs_copy() { # a copy of the real files roster-sync reads, for planting
    rm -rf "$tmp/rs"; mkdir -p "$tmp/rs/.github/workflows" "$tmp/rs/scripts/check/repo" "$tmp/rs/scripts/dev"
    cp "$REPO/.github/workflows/ci.yml" "$REPO/.github/workflows/sanitizers.yml" "$REPO/.github/workflows/crates-io.yml" "$tmp/rs/.github/workflows/"
    cp "$REPO/scripts/dev/cargo-deny-all.sh" "$tmp/rs/scripts/dev/"
    # Every fuzz workspace, and every manifest the deny job's script lists.
    for m in $(cd "$REPO" && find crates -path '*/fuzz/Cargo.toml') \
             $(bash "$REPO/scripts/dev/cargo-deny-all.sh" --list); do
        mkdir -p "$tmp/rs/$(dirname "$m")"; cp "$REPO/$m" "$tmp/rs/$m"
    done
}
rsync_() { ROSTER_METADATA="$tmp/ro/meta.json" RSYNC_FILES_ROOT="$tmp/rs" bash "$RSYNC"; }
rs_copy;                                                                         expect "roster-sync: the real files agree"                 0 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/sanitizers.yml" ' -p tst-hls' '';      expect "roster-sync: a crate dropped from a sanitizer job" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/crates-io.yml" ' tst-rist$' '';        expect "roster-sync: a crate dropped from the publish layers" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/crates-io.yml" 'publish-crates-layer.sh tst-core tst-pipeline' 'publish-crates-layer.sh tst-core'; plant "$tmp/rs/.github/workflows/crates-io.yml" 'tst-srt tst-rist$' 'tst-srt tst-rist tst-pipeline'
                                                                                 expect "roster-sync: a crate published before its dependency" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'name: macos-arm64' 'name: macos-arm64-gone'; expect "roster-sync: a gating build leg renamed away" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'continue: false' 'continue: true';          expect "roster-sync: a build leg made non-gating" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'continue-on-error: \${{ matrix.continue }}' 'continue-on-error: true'; expect "roster-sync: the build job made continue-on-error: true" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'name: windows-msvc-features' 'name: windows-msvc-features-gone'; expect "roster-sync: the windows features leg renamed away" 1 rsync_
rs_copy; mkdir -p "$tmp/rs/crates/tst-new/fuzz"; printf '[package]\nname = "tst-new-fuzz"\n' > "$tmp/rs/crates/tst-new/fuzz/Cargo.toml"
                                                                                 expect "roster-sync: a fuzz workspace the deny job does not check" 1 rsync_
expect_out "roster-sync: unchecked fuzz workspace" "crates/tst-new/fuzz/Cargo.toml"
rs_copy; plant "$tmp/rs/scripts/dev/cargo-deny-all.sh" 'crates/tst-core/fuzz/Cargo.toml' 'crates/tst-gone/fuzz/Cargo.toml'
                                                                                 expect "roster-sync: the deny job names a manifest that does not exist" 1 rsync_
expect_out "roster-sync: bogus manifest-path" "cargo-deny-all.sh lists a manifest that does not exist: crates/tst-gone/fuzz/Cargo.toml"
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" '^        run: bash scripts/dev/cargo-deny-all.sh$' '        run: echo skipped'
                                                                                 expect "roster-sync: the deny job no longer runs cargo-deny-all.sh" 1 rsync_
expect_out "roster-sync: deny job without the script" "ci.yml's deny job does not run scripts/dev/cargo-deny-all.sh"
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'run: bash scripts/check/python/address-tuples.sh' 'run: echo skipped'
                                                                                 expect "roster-sync: a python rail no step runs" 1 rsync_
expect_out "roster-sync: unwired python rail" "ci.yml's python-core job has no unconditional step running scripts/check/python/address-tuples.sh"
rs_copy; awk '{print} /name: check-py-address-tuples/ {print "        if: false"}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a python rail under if:" 1 rsync_
rs_copy; awk '{print} /name: check-py-address-tuples/ {print "        continue-on-error: true"}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a python rail that may fail" 1 rsync_
rs_copy; awk '{print} /name: check-py-address-tuples/ {print "        continue-on-error: false"}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: continue-on-error: false still runs the rail" 0 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'pass: no-default' 'pass: no-defaults';  expect "roster-sync: a test pass renamed away loses the union" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" "(github.event_name != 'pull_request')" '(true)'; expect "roster-sync: the main-only test job runs on PRs" 1 rsync_
expect_out "roster-sync: main-only job on PRs" "ci.yml test-main-extra no longer runs only off pull requests"
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'hash:\${{ matrix.shard }}/3' 'hash:\${{ matrix.shard }}/4'; expect "roster-sync: a partition denominator off the shard count" 1 rsync_
# Every job's if: carries the same guard, so awk edits test-platforms' own:
# its condition becomes the main-only one.
rs_copy; awk '/^  [A-Za-z0-9_-]+:$/ {f = ($0 == "  test-platforms:")} f && /^    if:/ {sub(/\(true\)/, "(github.event_name != '"'"'pull_request'"'"')")} {print}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a PR test job made main-only" 1 rsync_
expect_out "roster-sync: PR test job made main-only" "ci.yml test-platforms has a job-level if: other than the dispatch-sha guard"
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" 'flags: --no-default-features' 'flags: --all-features'; expect "roster-sync: an include entry whose flags do not match its pass" 1 rsync_
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" "^\(    \)\(if: .*(github.event_name != .pull_request.) }}\)$" '\1# \2'; expect "roster-sync: the main-only if: commented out" 1 rsync_
expect_out "roster-sync: main-only if: commented out" "ci.yml test-main-extra no longer runs only off pull requests"
# The dispatch-sha guard: a job without the need, a job whose if: drops the
# guard, and a job added at the end without either.
rs_copy; awk '/^  [A-Za-z0-9_-]+:$/ {f = ($0 == "  deny:")} f && $0 == "    needs: dispatch-sha" {next} {print}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a job without needs: dispatch-sha" 1 rsync_
expect_out "roster-sync: job without the need" "ci.yml deny does not need dispatch-sha"
rs_copy; awk '/^  [A-Za-z0-9_-]+:$/ {f = ($0 == "  deny:")} f && /^    if:/ {$0 = "    if: true"} {print}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a job whose if: drops the guard" 1 rsync_
expect_out "roster-sync: job if without the guard" "ci.yml deny: its job-level if: is not one line opening with the dispatch-sha guard"
rs_copy; printf '\n  late-job:\n    runs-on: ubuntu-24.04\n    steps:\n      - run: "true"\n' >> "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a job added without the guard" 1 rsync_
expect_out "roster-sync: new job without the guard" "ci.yml late-job does not need dispatch-sha"
# A job key with a trailing comment is still a job: walked, and its text read.
rs_copy; printf '\n  late-job: # added later\n    runs-on: ubuntu-24.04\n    steps:\n      - run: "true"\n' >> "$tmp/rs/.github/workflows/ci.yml"
                                                                                 expect "roster-sync: a job added with a commented key" 1 rsync_
expect_out "roster-sync: commented key" "ci.yml late-job does not need dispatch-sha"
rs_copy; plant "$tmp/rs/.github/workflows/ci.yml" '^  test-linux-musl:$' '  test-linux-musl:  # the musl build'
                                                                                 expect "roster-sync: a guarded job whose key carries a comment" 0 rsync_
# The guard runs a job only after the check passed or was skipped: a job that
# also runs when the check job was cancelled or lost fails.
rs_copy; awk '/^  [A-Za-z0-9_-]+:$/ {f = ($0 == "  deny:")} f && /^    if:/ {sub(/\(needs\.dispatch-sha\.result == .success. [|][|] needs\.dispatch-sha\.result == .skipped.\)/, "needs.dispatch-sha.result != '"'"'failure'"'"'")} {print}' "$tmp/rs/.github/workflows/ci.yml" > "$tmp/rs/ci.new" && mv "$tmp/rs/ci.new" "$tmp/rs/.github/workflows/ci.yml"
grep -q "^    if: .*result != 'failure'" "$tmp/rs/.github/workflows/ci.yml" || { echo "FAIL: roster-sync: the guard plant did not apply"; fail=1; }
                                                                                 expect "roster-sync: a guard that also runs after a cancelled check" 1 rsync_
expect_out "roster-sync: guard without the result check" "ci.yml deny: its job-level if: is not one line opening with the dispatch-sha guard"
rs_copy; rm "$tmp/rs/embedded/baremetal-qemu/Cargo.toml"
                                                                                 expect "roster-sync: a deny manifest gone from the checked tree" 1 rsync_
expect_out "roster-sync: deny manifest gone" "cargo-deny-all.sh lists a manifest that does not exist: embedded/baremetal-qemu/Cargo.toml"

# ---- network test binaries (scripts/check/repo/net-test-binaries.sh) ----
NTB="$DIR/../check/repo/net-test-binaries.sh"
mkdir -p "$tmp/ntb/tests/loopy"
printf 'fn t() { let _ = std::net::UdpSocket::bind("127.0.0.1:0"); }\n' > "$tmp/ntb/tests/loopy/a.rs"
printf '#[path = "loopy/a.rs"] mod a;\n' > "$tmp/ntb/tests/loopy.rs"
printf 'fn offline() {}\n' > "$tmp/ntb/tests/offline.rs"
cp "$tmp/ntb/tests/loopy.rs" "$tmp/ntb/tests/net_loopy.rs"
ntb_meta() { # <test target name>... : a metadata file listing those targets
    local t first=1
    { printf '{"workspace_root":"%s","workspace_members":["x"],"packages":[{"id":"x","name":"x","publish":[],"manifest_path":"%s/Cargo.toml","dependencies":[],"targets":[' "$tmp/ntb" "$tmp/ntb"
      for t in "$@"; do [ $first = 1 ] || printf ','; first=0; printf '{"name":"%s","kind":["test"],"src_path":"%s/tests/%s.rs"}' "$t" "$tmp/ntb" "$t"; done
      printf ']}]}\n'; } > "$tmp/ntb/meta.json"
}
ntb() { ROSTER_METADATA="$tmp/ntb/meta.json" NTB_NEXTEST="$tmp/ntb/nextest.toml" bash "$NTB"; }
printf 'filter = "binary(/^net_/)"\nfilter = "binary(/^net_/)"\nfilter = "binary(/^net_/)"\n' > "$tmp/ntb/nextest.toml"
ntb_meta net_loopy offline; expect "net binaries: socket binary named net_* passes"       0 ntb
ntb_meta loopy offline;     expect "net binaries: socket binary not named net_* fails"    1 ntb
ntb_meta;                   expect "net binaries: no test targets fails closed"           1 ntb
printf 'fn offline() {}\n' > "$tmp/ntb/tests/net_offline.rs"
ntb_meta net_offline;       expect "net binaries: a net_ binary with no socket fails"     1 ntb
ntb_meta net_loopy; printf 'filter = "binary(/^net_/)"\n' > "$tmp/ntb/nextest.toml"
                            expect "net binaries: a nextest override without the regex fails" 1 ntb

# ---- MSRV consistency (scripts/check/repo/msrv-consistency.sh) ----
MSRV="$DIR/../check/repo/msrv-consistency.sh"; v=9.99
ms_copy() {
    rm -rf "$tmp/ms"; mkdir -p "$tmp/ms/docs/languages" "$tmp/ms/docs/reference" "$tmp/ms/docs/start" "$tmp/ms/.github/workflows" "$tmp/ms/embedded/scripts/check" "$tmp/ms/scripts/interop" "$tmp/ms/crates/foo"
    for p in rust-toolchain.toml Cargo.toml CONTRIBUTING.md README.md docs/languages/rust.md docs/reference/compatibility.md docs/start/quickstart.md scripts/interop/README.md .github/workflows/ci.yml; do cp "$REPO/$p" "$tmp/ms/$p"; done
    printf '[package]\nname = "foo"\nrust-version.workspace = true\n' > "$tmp/ms/crates/foo/Cargo.toml"
}
ms() { MSRV_ROOT="$tmp/ms" bash "$MSRV"; }
pin="$(sed -nE 's/^[[:space:]]*channel[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' "$REPO/rust-toolchain.toml")"
ms_copy;                                                       expect "msrv: the real stated sites agree"              0 ms
ms_copy; plant "$tmp/ms/README.md" "$pin" "$v";                expect "msrv: a stated site drifts"                     1 ms
ms_copy; printf '[toolchain]\nchannel = "%s"\n' "$v" > "$tmp/ms/rust-toolchain.toml"; expect "msrv: channel bumped, stated sites not swept" 1 ms
ms_copy; rm "$tmp/ms/docs/reference/compatibility.md";         expect "msrv: a stated site file removed"               1 ms
ms_copy; printf '[toolchain]\nchannel = "stable"\n' > "$tmp/ms/rust-toolchain.toml"; expect "msrv: a non-numeric channel is not an MSRV" 1 ms
ms_copy; printf '        toolchain: "%s"\n' "$v" >> "$tmp/ms/.github/workflows/ci.yml";        expect "msrv: a workflow toolchain literal"   1 ms
ms_copy; printf '  RUSTUP_TOOLCHAIN: "%s"\n' "$v" >> "$tmp/ms/.github/workflows/ci.yml";      expect "msrv: a RUSTUP_TOOLCHAIN literal"     1 ms
ms_copy; printf 'rustup target add x --toolchain %s\n' "$v" > "$tmp/ms/embedded/scripts/check/g.sh"; expect "msrv: an embedded --toolchain literal" 1 ms
ms_copy; printf 'cargo +%s fmt\n' "$v" > "$tmp/ms/scripts/x.sh";                       expect "msrv: a cargo +X literal"                1 ms
ms_copy; printf 'rustup toolchain install %s\n' "$v" > "$tmp/ms/scripts/x.sh";            expect "msrv: a toolchain install X literal"     1 ms
ms_copy; mkdir -p "$tmp/ms/embedded/freertos-srt/substrate"; printf 'rustup target add x --toolchain %s\n' "$v" > "$tmp/ms/embedded/freertos-srt/substrate/b.sh"; expect "msrv: a freertos substrate --toolchain literal" 1 ms
ms_copy; printf '      - uses: dtolnay/rust-toolchain@%s\n' "$v" >> "$tmp/ms/.github/workflows/ci.yml"; expect "msrv: a dtolnay/rust-toolchain@X.Y pin" 1 ms
ms_copy; printf '[package]\nname = "foo"\nrust-version = "%s"\n' "$pin" > "$tmp/ms/crates/foo/Cargo.toml"; expect "msrv: a member manifest with its own rust-version" 1 ms

# ---- roster-sync check 5: every member inherits [workspace.lints] ----
mkdir -p "$tmp/ro/nolints" "$tmp/ro/lints"
printf '[package]\nname = "tst-core"\n' > "$tmp/ro/nolints/Cargo.toml"
printf '[package]\nname = "tst-core"\n\n[lints]\nworkspace = true\n' > "$tmp/ro/lints/Cargo.toml"
for v in nolints lints; do
    python3 -I -c '
import json, sys
m = json.load(open(sys.argv[1]))
for p in m["packages"]:
    if p["name"] == "tst-core":
        p["manifest_path"] = sys.argv[2]
json.dump(m, open(sys.argv[3], "w"))' "$tmp/ro/meta.json" "$tmp/ro/$v/Cargo.toml" "$tmp/ro/meta-$v.json"
done
rs_copy
rs_lints() { ROSTER_METADATA="$tmp/ro/meta-$1.json" RSYNC_FILES_ROOT="$tmp/rs" bash "$RSYNC"; }
rs_nolints() { rs_lints nolints; }
rs_withlints() { rs_lints lints; }
expect "roster-sync: a member manifest without [lints] workspace = true" 1 rs_nolints
expect "roster-sync: the same member with the lint table inherited"       0 rs_withlints

# ---- no unreachable / .expect in binding production code (scripts/check/repo/no-unreachable-expect-in-bindings.sh) ----
NUE="$DIR/../check/repo/no-unreachable-expect-in-bindings.sh"
mkdir -p "$tmp/nue/x/src"
nue() { NUE_ROOT="$tmp/nue" NUE_DIRS="x/src" bash "$NUE"; }
nue_src() { printf "$1" > "$tmp/nue/x/src/lib.rs"; } # the fixture is $tmp/nue/x/src/lib.rs
nue_src 'fn a() -> u8 { let v: Option<u8> = None; v.expect("boom") }\n#[cfg(test)]\nmod t { fn b() { unreachable!() } }\n'
expect "no-unreachable-expect: production .expect(" 1 nue
nue_src 'fn a() -> u8 { 1 }\n#[cfg(test)]\nmod t { fn b() { unreachable!(); let v: Option<u8> = None; v.expect("x"); } }\n'
expect "no-unreachable-expect: test-module unreachable!/.expect( ignored" 0 nue
nue_src 'fn a() { match 1 { 1 => {}, _ => unreachable!("no") } }\n'
expect "no-unreachable-expect: production unreachable!" 1 nue
nue_src '/// Never `.expect()` here; see also unreachable!.\n//! module prose naming .expect(\nfn a() -> u8 { 1 }\n'
expect "no-unreachable-expect: comment prose naming unreachable!/.expect(" 0 nue
nue_src 'fn a() -> u8 { let v: Option<u8> = None; v.expect("boom") } // trailing note\n'
expect "no-unreachable-expect: a trailing comment does not shield the code on its line" 1 nue
nue_src 'struct S;\nimpl S {\n    #[cfg(test)]\n    fn t() {}\n}\nfn a() -> u8 { let v: Option<u8> = None; v.expect("boom") }\n'
expect "no-unreachable-expect: an indented #[cfg(test)] does not end the production region" 1 nue
nue_src 'fn a() -> u8 { 1 }\n'
expect "no-unreachable-expect: a clean file" 0 nue
# A column-0 #[cfg(test)] on a NON-module item is not the file tail: a next-line
# item, a same-line item, and a multi-line fn whose own body may `.expect(`.
nue_src '#[cfg(test)]\nextern crate std;\nfn a() -> u8 { let v: Option<u8> = None; v.expect("boom") }\n'
expect "no-unreachable-expect: a cfg(test) extern-crate item does not end the production region" 1 nue
nue_src '#[cfg(test)] use core::fmt::Debug;\nfn a() { unreachable!("boom") }\n'
expect "no-unreachable-expect: a same-line cfg(test) item does not end the production region" 1 nue
nue_src '#[cfg(test)]\npub(crate) fn helper() -> u8 {\n    let v: Option<u8> = None;\n    v.expect("fine in a test helper")\n}\nfn a() -> u8 { 1 }\n'
expect "no-unreachable-expect: a cfg(test) fn body may expect, and scanning resumes after it" 0 nue
nue_src '#[cfg(test)]\npub(crate) fn helper() -> u8 {\n    1\n}\nfn a() -> u8 { let v: Option<u8> = None; v.expect("boom") }\n'
expect "no-unreachable-expect: production code AFTER a cfg(test) fn is still scanned" 1 nue

# kind-equivalence: a hand-edited Python member value fails the generated == committed check.
KE_REPO="$(cd "$DIR/../.." && pwd)"
ke="$tmp/kind-equiv"
mkdir -p "$ke/scripts/ratchets" "$ke/bindings/python/python/tstrans" "$ke/bindings/jvm/src/main/java/org/tstrans"
cp "$KE_REPO/scripts/ratchets/kind-equivalence.tsv" "$ke/scripts/ratchets/"
cp "$KE_REPO/bindings/python/python/tstrans/exceptions.py" "$ke/bindings/python/python/tstrans/"
cp "$KE_REPO"/bindings/jvm/src/main/java/org/tstrans/*Exception.java "$ke/bindings/jvm/src/main/java/org/tstrans/"
expect "kind-equivalence: an unchanged copy passes" 0 env KIND_EQUIV_ROOT="$ke" bash "$KE_REPO/scripts/check/repo/kind-equivalence.sh"
plant "$ke/bindings/python/python/tstrans/exceptions.py" '    INPUT_MALFORMED = 0' '    INPUT_MALFORMED = 99'
expect "kind-equivalence: a hand-edited Python value fails" 1 env KIND_EQUIV_ROOT="$ke" bash "$KE_REPO/scripts/check/repo/kind-equivalence.sh"

# dependency-lattice: a false row fails, the committed table passes.
printf 'tst-core\t(default)\t-\tserde_json\n' > "$tmp/lattice.tsv"
expect "dependency-lattice: a plane holding a forbidden crate fails" 1 env LATTICE_TSV="$tmp/lattice.tsv" bash scripts/check/repo/dependency-lattice.sh
grep -q 'contains serde_json' "$tmp/out" || { echo "FAIL: dependency-lattice: the forbidden-crate row failed for another reason"; sed 's/^/    /' "$tmp/out"; fail=1; }
expect "dependency-lattice: the committed table passes"              0 bash scripts/check/repo/dependency-lattice.sh

# abi-compat: the C ABI compatibility rail judges planted C libraries (SKIPs without abidiff).
expect "abi-compat: the planted-library matrix" 0 bash scripts/check/c/tests/abi-compat-selftest.sh
expect "extern-c-ffi-catch: the rail flags each violation class of its negative fixture" 0 bash scripts/check/c/tests/extern-c-ffi-catch-selftest.sh
expect "release-vm-soak: the ci-green and launch handshake" 0 bash scripts/interop/tests/release-vm-soak-selftest.sh
expect "release-vm-setup: the architecture stamps and the per-arch browser install" 0 bash scripts/interop/tests/release-vm-setup-selftest.sh
expect "release-vm-corpus: a redirected cargo target directory ends the phase" 0 bash scripts/interop/tests/release-vm-corpus-selftest.sh
expect "release-version-check: a release run is refused on an unswept or tagless checkout" 0 bash scripts/interop/tests/release-version-check-selftest.sh
expect "lib.sh require_built_commit: a soak runs only a binary built from HEAD" 0 bash scripts/interop/tests/lib-built-commit-selftest.sh
expect "soak.sh: a reused outdir's results and row are never this run's; what a launch refuses before it builds" 0 bash scripts/interop/tests/soak-selftest.sh
expect "semver-checks: the previous tag is recorded before the tool is needed" 0 bash scripts/dev/test_semver_checks.sh

# publish-guards: a callable workflow's publish-shaped job keeps `!inputs.dry_run` as a
# top-level conjunct of its `if:`; any job with an environment is tag-only; every job
# pins every remote action to a commit sha.
pg="$tmp/publish-guards"; mkdir -p "$pg"
NEG='its `if:` does not negate inputs.dry_run'
TAGONLY="has an environment but its \`if:\` does not require github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"
cat > "$pg/bad.yml" <<'YML'
name: bad
on:
  workflow_call:
    inputs:
      dry_run: {type: boolean, default: false}
jobs:
  publish:
    runs-on: ubuntu-latest
    if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v') && github.ref_type == 'tag'
    environment: pypi
    steps:
      - run: echo hi
YML
# Each variant rewrites the last conjunct, so the tag-only conjuncts stay in place.
G="github.ref_type == 'tag'"
sed "s/$G/!inputs.dry_run/" "$pg/bad.yml" > "$pg/good.yml"
sed "s/$G/inputs.dry_run/" "$pg/bad.yml" > "$pg/inverted.yml"
sed "s/$G/$G || !inputs.dry_run/" "$pg/bad.yml" > "$pg/disjunct.yml"
sed "s/^    if: \(.*\) && $G\$/    if: \${{ \1 \&\& !inputs.dry_run }}/" "$pg/bad.yml" > "$pg/wrapped.yml"
sed "s/ && $G/  # !inputs.dry_run/" "$pg/bad.yml" > "$pg/commented.yml"
sed "s/$G/!(inputs.dry_run == false)/" "$pg/bad.yml" > "$pg/negwrap.yml"
sed "s/$G/!inputs.dry_run_x/" "$pg/bad.yml" > "$pg/suffix.yml"
sed "s/$G/!(!inputs.dry_run)/" "$pg/bad.yml" > "$pg/doubleneg.yml"
sed "s/$G/!(github.ref == 'x' \&\& !inputs.dry_run)/" "$pg/bad.yml" > "$pg/negconj.yml"
sed "s/$G/(!inputs.dry_run) \&\& $G/" "$pg/bad.yml" > "$pg/paren.yml"
sed "s/'push'/\"push\"/; s/'refs\/tags\/v'/\"refs\/tags\/v\"/" "$pg/good.yml" > "$pg/dquote.yml"

# Tag-only environments, in a workflow nothing calls.
cat > "$pg/env-good.yml" <<'YML'
name: env
on: push
jobs:
  deploy:
    runs-on: ubuntu-latest
    if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')
    environment: crates-io
    steps:
      - run: echo hi
YML
sed "s/ && startsWith(github.ref, 'refs\/tags\/v')//" "$pg/env-good.yml" > "$pg/env-push.yml"
grep -v '^    if:' "$pg/env-good.yml" > "$pg/env-noif.yml"
sed "s/'refs\/tags\/v')\$/'refs\/tags\/v') || true/" "$pg/env-good.yml" > "$pg/env-disj.yml"

# Every job pins its actions, credential-bearing or not.
SHA=0123456789abcdef0123456789abcdef01234567
sed "s/      - run: echo hi/      - uses: actions\/checkout@v5\n      - run: echo hi/" "$pg/env-good.yml" > "$pg/pin-env.yml"
sed "s/@v5/@$SHA  # v5/" "$pg/pin-env.yml" > "$pg/pin-good.yml"
sed "s/@v5/@${SHA}0/" "$pg/pin-env.yml" > "$pg/pin-long.yml"
cat > "$pg/pin-idtoken.yml" <<'YML'
name: idtoken
on: pull_request
jobs:
  attest:
    runs-on: ubuntu-latest
    permissions:
      contents: read
      id-token: write
    steps:
      - uses: actions/attest-build-provenance@v3
YML
sed "s/^    permissions:\$/    permissions: write-all/; /^      contents: read\$/d; /^      id-token: write\$/d" "$pg/pin-idtoken.yml" > "$pg/pin-writeall.yml"
cat > "$pg/pin-top.yml" <<'YML'
name: top
on: pull_request
permissions:
  contents: read
  id-token: write
jobs:
  attest:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/attest-build-provenance@v3
YML
sed "s/^      id-token: write\$/      contents: write/; /^      contents: read\$/d" "$pg/pin-idtoken.yml" > "$pg/pin-contents.yml"
sed "s/^  id-token: write\$/  contents: write/; /^  contents: read\$/d" "$pg/pin-top.yml" > "$pg/pin-top-contents.yml"
cat > "$pg/pin-noid.yml" <<'YML'
name: noid
on: pull_request
permissions:
  contents: read
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v5
YML
# A local composite action runs inside the job: its own `uses:` are held to the same rule.
mkdir -p "$pg/repo/.github/workflows" "$pg/repo/.github/actions/setup"
cat > "$pg/repo/.github/workflows/local.yml" <<'YML'
name: local
on: pull_request
jobs:
  attest:
    runs-on: ubuntu-latest
    permissions:
      id-token: write
    steps:
      - uses: ./.github/actions/setup
YML
sed 's/setup$/missing/' "$pg/repo/.github/workflows/local.yml" > "$pg/repo/.github/workflows/local-missing.yml"
# The same composite in a job that holds no credential is held to the rule too.
cat > "$pg/repo/.github/workflows/local-nocred.yml" <<'YML'
name: local-nocred
on: pull_request
permissions:
  contents: read
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: ./.github/actions/setup
YML
cat > "$pg/repo/.github/actions/setup/action.yml" <<'YML'
name: setup
runs:
  using: composite
  steps:
    - uses: dtolnay/rust-toolchain@stable
YML
# A local composite that calls another local composite is refused: the rail follows one level.
mkdir -p "$pg/repo/.github/actions/outer"
cat > "$pg/repo/.github/actions/outer/action.yml" <<'YML'
name: outer
runs:
  using: composite
  steps:
    - uses: ./.github/actions/setup
YML
sed 's/setup$/outer/' "$pg/repo/.github/workflows/local.yml" > "$pg/repo/.github/workflows/local-nested.yml"

# publish-guards, caller side: a job calling a callable workflow that declares dry_run must pass `dry_run: true`.
cat > "$pg/callee.yml" <<'YML'
name: callee
on:
  workflow_call:
    inputs:
      dry_run: {type: boolean, default: false}
jobs:
  t:
    runs-on: ubuntu-latest
    steps:
      - run: echo hi
YML
cat > "$pg/caller-bad.yml" <<'YML'
name: caller
on: push
jobs:
  call:
    uses: ./.github/workflows/callee.yml
    with:
      dry_run: false
YML
cat > "$pg/caller-omit.yml" <<'YML'
name: caller
on: push
jobs:
  call:
    uses: ./.github/workflows/callee.yml
YML
sed 's/dry_run: false/dry_run: true/' "$pg/caller-bad.yml" > "$pg/caller-good.yml"
# publish-guards, artefact guards: a wheel job runs the hook-name check, the
# JVM build action guards its library before the upload, a JAR upload's job
# guards the JARs; a guard step under `if:` or `continue-on-error: true`, or
# named only after a shell `#`, does not count; a python-wheels.yml or
# jvm-jar.yml with nothing to check fails closed.
WHEEL_MSG='builds a wheel but no step runs `hook_names.py absent-in` on it'
SHIP_MSG='runs no `jvm-hook-guard.sh check` on the library before its upload step'
EXPECT_MSG='runs no `jvm-hook-guard.sh check --expect-hooks` on the hook build'
JAR_MSG='uploads a JAR but no step runs `jvm-hook-guard.sh check` over the JARs'
wire_tree() { # <dir>: a repository whose artefact guards are all in place
  mkdir -p "$1/.github/workflows" "$1/.github/actions/jvm-build"
  cat > "$1/.github/workflows/python-wheels.yml" <<YML
name: wheels
on: push
jobs:
  linux-wheel:
    runs-on: ubuntu-latest
    steps:
      - uses: PyO3/maturin-action@$SHA
        with:
          args: --release --out dist
      - name: No test-only names in the wheel
        run: |
          check=tests/_builders/hook_names.py
          python "\$check" absent-in dist/*.whl
      - uses: actions/upload-artifact@$SHA
        with:
          path: dist/*.whl
  sdist:
    runs-on: ubuntu-latest
    steps:
      - uses: PyO3/maturin-action@$SHA
        with:
          command: sdist
YML
  cat > "$1/.github/workflows/jvm-jar.yml" <<YML
name: jvm
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: ./.github/actions/jvm-build
  assemble:
    runs-on: ubuntu-latest
    steps:
      - run: ./gradlew fatJar
      - uses: actions/upload-artifact@$SHA
        with:
          path: build/libs/tstrans-jvm*.jar
      - name: No archive carries a test hook
        run: |
          bash scripts/ci/jvm-hook-guard.sh check build/libs/*.jar
YML
  cat > "$1/.github/actions/jvm-build/action.yml" <<YML
name: jvm-build
runs:
  using: composite
  steps:
    - name: Hook guard sees the hooks in a hook build
      shell: bash
      run: bash scripts/ci/jvm-hook-guard.sh check --expect-hooks native/libtstjni.*
    - name: Shipped native lib has no test-hook symbol
      shell: bash
      run: bash scripts/ci/jvm-hook-guard.sh check upload/native/libtstjni.*
    - uses: actions/upload-artifact@$SHA
      with:
        path: upload/
YML
}
for t in good wheel-nocheck wheel-comment wheel-if noship shiplate ship-coe ship-trailing noexpect nojar jar-trailing empty; do wire_tree "$pg/wire-$t"; done
# after <file> <ERE> <line> : insert <line> after every line matching <ERE>.
after() { awk -v re="$2" -v add="$3" '{print} $0 ~ re {print add}' "$1" > "$1.new" && mv "$1.new" "$1"; }
after "$pg/wire-good/.github/workflows/python-wheels.yml" 'name: No test-only names' '        continue-on-error: false'
after "$pg/wire-wheel-if/.github/workflows/python-wheels.yml" 'name: No test-only names' '        if: false'
after "$pg/wire-ship-coe/.github/actions/jvm-build/action.yml" 'name: Shipped native lib' '      continue-on-error: true'
plant "$pg/wire-ship-trailing/.github/actions/jvm-build/action.yml" 'run: bash scripts/ci/jvm-hook-guard.sh check upload/' 'run: echo skip # bash scripts/ci/jvm-hook-guard.sh check upload/'
plant "$pg/wire-jar-trailing/.github/workflows/jvm-jar.yml" '          bash scripts/ci/jvm-hook-guard.sh check build' '          echo ok # bash scripts/ci/jvm-hook-guard.sh check build'
plant "$pg/wire-wheel-nocheck/.github/workflows/python-wheels.yml" 'absent-in' 'present-in'
plant "$pg/wire-wheel-comment/.github/workflows/python-wheels.yml" 'python "$check" absent-in' '# python "$check" absent-in'
plant "$pg/wire-noship/.github/actions/jvm-build/action.yml" 'check upload/' 'version upload/'
plant "$pg/wire-noexpect/.github/actions/jvm-build/action.yml" 'check --expect-hooks' 'symbols --expect-hooks'
plant "$pg/wire-nojar/.github/workflows/jvm-jar.yml" 'check build/libs' 'list build/libs'
# The shipped-library guard moved after the upload guards nothing it uploads.
cat > "$pg/wire-shiplate/.github/actions/jvm-build/action.yml" <<YML
name: jvm-build
runs:
  using: composite
  steps:
    - run: bash scripts/ci/jvm-hook-guard.sh check --expect-hooks native/libtstjni.*
      shell: bash
    - uses: actions/upload-artifact@$SHA
      with:
        path: upload/
    - run: bash scripts/ci/jvm-hook-guard.sh check upload/native/libtstjni.*
      shell: bash
YML
cat > "$pg/wire-empty/.github/workflows/python-wheels.yml" <<YML
name: wheels
on: push
jobs:
  sdist:
    runs-on: ubuntu-latest
    steps:
      - uses: PyO3/maturin-action@$SHA
        with:
          command: sdist
YML
cat > "$pg/wire-empty/.github/workflows/jvm-jar.yml" <<'YML'
name: jvm
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: ./gradlew build
YML
# a python3 without PyYAML forces the awk fallback
mkdir -p "$pg/noyaml"
real_py="$(command -v python3)"
printf '#!/bin/sh\n[ "$1" = "-c" ] && exit 1\nexec %s "$@"\n' "$real_py" > "$pg/noyaml/python3"
chmod +x "$pg/noyaml/python3"
PGS=scripts/check/repo/publish-guards.sh
for mode in python awk; do
  if [[ $mode == awk ]]; then pre=(env PATH="$pg/noyaml:$PATH"); else pre=(); fi
  expect "publish-guards ($mode): an unguarded callable publish job fails" 1 "${pre[@]}" bash $PGS "$pg/bad.yml"
  expect_out "publish-guards ($mode): bad" "$pg/bad.yml: job 'publish' is publish-shaped and callable but $NEG"
  expect "publish-guards ($mode): a guarded job passes" 0 "${pre[@]}" bash $PGS "$pg/good.yml"
  expect "publish-guards ($mode): a caller passing dry_run: false fails" 1 "${pre[@]}" bash $PGS "$pg/caller-bad.yml"
  expect_out "publish-guards ($mode): caller-bad" "$pg/caller-bad.yml: job 'call' calls ./.github/workflows/callee.yml but does not pass \`with: dry_run: true\`"
  expect "publish-guards ($mode): a caller omitting dry_run fails" 1 "${pre[@]}" bash $PGS "$pg/caller-omit.yml"
  expect "publish-guards ($mode): a caller passing dry_run: true passes" 0 "${pre[@]}" bash $PGS "$pg/caller-good.yml"
  # A guard must make the job impossible under dry_run: true; a mention is not a guard.
  for f in inverted disjunct commented negwrap suffix doubleneg negconj; do
    expect "publish-guards ($mode): $f fails" 1 "${pre[@]}" bash $PGS "$pg/$f.yml"
    expect_out "publish-guards ($mode): $f" "$pg/$f.yml: job 'publish' is publish-shaped and callable but $NEG"
  done
  expect "publish-guards ($mode): a wrapped negated guard passes" 0 "${pre[@]}" bash $PGS "$pg/wrapped.yml"
  expect "publish-guards ($mode): a parenthesised conjunct passes" 0 "${pre[@]}" bash $PGS "$pg/paren.yml"
  expect "publish-guards ($mode): double-quoted tag conjuncts pass" 0 "${pre[@]}" bash $PGS "$pg/dquote.yml"
  expect "publish-guards ($mode): a tag-only environment passes" 0 "${pre[@]}" bash $PGS "$pg/env-good.yml"
  for f in env-push env-noif env-disj; do
    expect "publish-guards ($mode): $f fails" 1 "${pre[@]}" bash $PGS "$pg/$f.yml"
    expect_out "publish-guards ($mode): $f" "$pg/$f.yml: job 'deploy' $TAGONLY"
  done
  expect "publish-guards ($mode): an environment job with a tag-floating action fails" 1 "${pre[@]}" bash $PGS "$pg/pin-env.yml"
  expect_out "publish-guards ($mode): pin-env" "$pg/pin-env.yml: job 'deploy' uses actions/checkout@v5, which is not pinned to a commit sha"
  expect "publish-guards ($mode): a sha-pinned action passes" 0 "${pre[@]}" bash $PGS "$pg/pin-good.yml"
  expect "publish-guards ($mode): a 41-hex ref is not a sha" 1 "${pre[@]}" bash $PGS "$pg/pin-long.yml"
  for f in pin-idtoken pin-writeall pin-top pin-contents pin-top-contents; do
    expect "publish-guards ($mode): $f fails" 1 "${pre[@]}" bash $PGS "$pg/$f.yml"
    expect_out "publish-guards ($mode): $f" "$pg/$f.yml: job 'attest' uses actions/attest-build-provenance@v3, which is not pinned to a commit sha"
  done
  expect "publish-guards ($mode): a job without credentials fails too" 1 "${pre[@]}" bash $PGS "$pg/pin-noid.yml"
  expect_out "publish-guards ($mode): pin-noid" "$pg/pin-noid.yml: job 'build' uses actions/checkout@v5, which is not pinned to a commit sha"
  expect "publish-guards ($mode): a local action's floating ref fails" 1 "${pre[@]}" bash $PGS "$pg/repo/.github/workflows/local.yml"
  expect_out "publish-guards ($mode): local" "$pg/repo/.github/workflows/local.yml: job 'attest' uses ./.github/actions/setup, whose step uses dtolnay/rust-toolchain@stable, which is not pinned to a commit sha"
  expect "publish-guards ($mode): a credential-free job's local action with a floating ref fails" 1 "${pre[@]}" bash $PGS "$pg/repo/.github/workflows/local-nocred.yml"
  expect_out "publish-guards ($mode): local-nocred" "$pg/repo/.github/workflows/local-nocred.yml: job 'build' uses ./.github/actions/setup, whose step uses dtolnay/rust-toolchain@stable, which is not pinned to a commit sha"
  expect "publish-guards ($mode): an unreadable local action fails" 1 "${pre[@]}" bash $PGS "$pg/repo/.github/workflows/local-missing.yml"
  expect_out "publish-guards ($mode): local-missing" "$pg/repo/.github/workflows/local-missing.yml: job 'attest' uses ./.github/actions/missing, but ./.github/actions/missing/action.yml cannot be read"
  expect "publish-guards ($mode): a local action inside a local action fails" 1 "${pre[@]}" bash $PGS "$pg/repo/.github/workflows/local-nested.yml"
  expect_out "publish-guards ($mode): local-nested" "$pg/repo/.github/workflows/local-nested.yml: job 'attest' uses ./.github/actions/outer, whose step uses the local action ./.github/actions/setup, which this rail does not follow"
  W="$pg/wire-good/.github/workflows"
  expect "publish-guards ($mode): every artefact guard in place passes" 0 "${pre[@]}" bash $PGS "$W/python-wheels.yml" "$W/jvm-jar.yml"
  for t in wheel-nocheck wheel-comment wheel-if; do
    W="$pg/wire-$t/.github/workflows"
    expect "publish-guards ($mode): $t fails" 1 "${pre[@]}" bash $PGS "$W/python-wheels.yml"
    expect_out "publish-guards ($mode): $t" "$W/python-wheels.yml: job 'linux-wheel' $WHEEL_MSG"
  done
  for t in noship shiplate ship-coe ship-trailing; do
    W="$pg/wire-$t/.github/workflows"
    expect "publish-guards ($mode): $t fails" 1 "${pre[@]}" bash $PGS "$W/jvm-jar.yml"
    expect_out "publish-guards ($mode): $t" "$W/jvm-jar.yml: job 'build' uses ./.github/actions/jvm-build, which $SHIP_MSG"
  done
  W="$pg/wire-noexpect/.github/workflows"
  expect "publish-guards ($mode): noexpect fails" 1 "${pre[@]}" bash $PGS "$W/jvm-jar.yml"
  expect_out "publish-guards ($mode): noexpect" "$W/jvm-jar.yml: job 'build' uses ./.github/actions/jvm-build, which $EXPECT_MSG"
  for t in nojar jar-trailing; do
    W="$pg/wire-$t/.github/workflows"
    expect "publish-guards ($mode): $t fails" 1 "${pre[@]}" bash $PGS "$W/jvm-jar.yml"
    expect_out "publish-guards ($mode): $t" "$W/jvm-jar.yml: job 'assemble' $JAR_MSG"
  done
  W="$pg/wire-empty/.github/workflows"
  expect "publish-guards ($mode): a python-wheels.yml building no wheel fails closed" 1 "${pre[@]}" bash $PGS "$W/python-wheels.yml"
  expect_out "publish-guards ($mode): no wheel" "$W/python-wheels.yml: no job builds a wheel, so the hook-name rule checks nothing"
  expect "publish-guards ($mode): a jvm-jar.yml with no build action and no JAR fails closed" 1 "${pre[@]}" bash $PGS "$W/jvm-jar.yml"
  expect_out "publish-guards ($mode): no build action" "$W/jvm-jar.yml: no job uses ./.github/actions/jvm-build, so the library guard rule checks nothing"
  expect_out "publish-guards ($mode): no JAR" "$W/jvm-jar.yml: no job uploads a JAR, so the JAR guard rule checks nothing"
done
plant "$pg/repo/.github/actions/setup/action.yml" '@stable' "@$SHA"
for mode in python awk; do
  if [[ $mode == awk ]]; then pre=(env PATH="$pg/noyaml:$PATH"); else pre=(); fi
  expect "publish-guards ($mode): a local action with pinned refs passes" 0 "${pre[@]}" bash $PGS "$pg/repo/.github/workflows/local.yml"
done

# ---- fixture hashes (scripts/check/repo/fixture-hashes.sh) ----
# Every [[file]] record carries exactly one path and one sha256, and a path is
# listed once: a record that lost its hash or a duplicated record is not
# provenance, however the closure check reads.
FH="$DIR/../check/repo/fixture-hashes.sh"
fx="$tmp/fixture-hashes"; mkdir -p "$fx/tests/coverage" "$fx/fx"
git -C "$fx" init -q
printf 'a\n' > "$fx/fx/a.bin"; printf 'b\n' > "$fx/fx/b.bin"
printf '[[group]]\nroot = "fx"\n' > "$fx/tests/coverage/fixture-manifest.toml"
git -C "$fx" add -A
fx_good="$fx/good.toml"
{ printf '# header\n\n'
  for f in fx/a.bin fx/b.bin; do
    printf '[[file]]\npath = "%s"\nsha256 = "%s"\n\n' "$f" "$(cd "$fx" && sha256sum "$f" | cut -d' ' -f1)"
  done; } > "$fx_good"
fx_case() { cp "$1" "$fx/tests/coverage/fixture-hashes.toml"; }
fx_case "$fx_good"
expect "fixture-hashes: a complete inventory passes" 0 env FIXTURE_ROOT="$fx" bash "$FH"
awk '/^sha256 = / && !d {d=1; next} {print}' "$fx_good" > "$fx/nosha.toml"
fx_case "$fx/nosha.toml"
expect "fixture-hashes: a record without its sha256 fails" 1 env FIXTURE_ROOT="$fx" bash "$FH"
expect_out "fixture-hashes: nosha" "FAIL: row 1: missing sha256 for fx/a.bin"
{ cat "$fx_good"; awk '/^\[\[file\]\]/{n++} n==1' "$fx_good"; } > "$fx/dup.toml"
fx_case "$fx/dup.toml"
expect "fixture-hashes: a duplicated record fails" 1 env FIXTURE_ROOT="$fx" bash "$FH"
expect_out "fixture-hashes: dup" "FAIL: listed twice: fx/a.bin"
awk '{print} /^path = "fx\/a.bin"/{print "path = \"fx/b.bin\""}' "$fx_good" > "$fx/twopath.toml"
fx_case "$fx/twopath.toml"
expect "fixture-hashes: a record with two path lines fails" 1 env FIXTURE_ROOT="$fx" bash "$FH"
expect_out "fixture-hashes: twopath" "FAIL: row 1: two path lines"

# ---- coverage manifests (scripts/check/repo/test-manifests.sh) ----
# The rail reads the manifests as TOML and checks each row on its own: a file
# that does not parse fails naming the file, and a blocked_bug entry without
# its own expiry marker fails even when another entry carries two.
TM="$DIR/../check/repo/test-manifests.sh"
tm="$tmp/test-manifests"; mkdir -p "$tm"
for f in fixture-manifest.toml skip-ledger.toml stream-matrix.toml README.md; do
    cp "$DIR/../../tests/coverage/$f" "$tm/$f"
done
expect "test-manifests: the real manifests pass from a copy" 0 env TEST_MANIFESTS_DIR="$tm" bash "$TM"
cp "$tm/stream-matrix.toml" "$tm/stream-matrix.orig"
plant "$tm/stream-matrix.toml" '^\[video\]$' '[video'
expect "test-manifests: an unclosed [ in stream-matrix.toml fails" 1 env TEST_MANIFESTS_DIR="$tm" bash "$TM"
expect_out "test-manifests: parse error" "FAIL: $tm/stream-matrix.toml: "
cp "$tm/stream-matrix.orig" "$tm/stream-matrix.toml"
cat > "$tm/skip-ledger.toml" <<'EOF'
[[skip]]
test = "unmarked"
crate = "x"
class = "blocked_bug"

[[skip]]
test = "twice_marked"
crate = "x"
class = "slow"
expires_after = "2099-01-01"
resolved = "2026-01-01"
EOF
expect "test-manifests: a blocked_bug entry without its own marker fails" 1 env TEST_MANIFESTS_DIR="$tm" bash "$TM"
expect_out "test-manifests: per-row marker" "unmarked"
# A single table where an array of tables belongs, or an element that is not
# a table, is a FAIL line naming the file, not a Python traceback.
printf '[skip]\ntest = "one"\ncrate = "x"\nclass = "slow"\n' > "$tm/skip-ledger.toml"
expect "test-manifests: a single [skip] table fails" 1 env TEST_MANIFESTS_DIR="$tm" bash "$TM"
expect_out "test-manifests: single [skip]" "FAIL: $tm/skip-ledger.toml: skip must be an array of tables ([[skip]])"
cp "$tmp/out" "$tmp/tm-out"; expect "test-manifests: a single [skip] table prints no traceback" 1 grep -q Traceback "$tmp/tm-out"
cp "$DIR/../../tests/coverage/skip-ledger.toml" "$tm/skip-ledger.toml"
cp "$tm/fixture-manifest.toml" "$tm/fixture-manifest.orig"
printf 'group = ["crates/x"]\n' > "$tm/fixture-manifest.toml"
expect "test-manifests: a group element that is not a table fails" 1 env TEST_MANIFESTS_DIR="$tm" bash "$TM"
expect_out "test-manifests: non-table group" "FAIL: $tm/fixture-manifest.toml: group 1 is not a table"
cp "$tmp/out" "$tmp/tm-out"; expect "test-manifests: a non-table group prints no traceback" 1 grep -q Traceback "$tmp/tm-out"
cp "$tm/fixture-manifest.orig" "$tm/fixture-manifest.toml"

# ---- JVM ordinal sites (scripts/check/jvm/ordinal-sites.sh) ----
# Every `.ordinal()` in the JVM main sources is a pinned site: a new one fails
# naming it, a gone one fails naming it, a comment mention is not a site.
OS="$DIR/../check/jvm/ordinal-sites.sh"
os="$tmp/ordinal-sites"; mkdir -p "$os/java/org/tstrans/x"
printf 'class A {\n    void f() { n(mode.ordinal(), cfg.av1Carriage().ordinal()); }\n    // Mode.ordinal() order is pinned\n    int g;  // Kind.ordinal(): 0 = A\n}\n' > "$os/java/org/tstrans/x/A.java"
os_run() { ORDINAL_SITES_JAVA_DIR="$os/java" ORDINAL_SITES_LIST="$os/list.tsv" bash "$OS" "$@"; }
expect "ordinal sites: a missing pinned list fails" 2 os_run
os_run --regen >/dev/null
expect "ordinal sites: the regenerated list passes" 0 os_run
expect_out "ordinal sites: comments are not sites" "ordinal-sites: OK (2 pinned sites)"
cp "$os/java/org/tstrans/x/A.java" "$os/A.orig"
printf 'class B {\n    void h() { n(kind.ordinal()); }\n}\n' > "$os/java/org/tstrans/x/B.java"
expect "ordinal sites: a new site fails" 1 os_run
expect_out "ordinal sites: new" "FAIL: ordinal-sites: new ordinal site org/tstrans/x/B.java: kind.ordinal()"
rm "$os/java/org/tstrans/x/B.java"
plant "$os/java/org/tstrans/x/A.java" 'mode.ordinal(), ' ''
expect "ordinal sites: a removed site fails" 1 os_run
expect_out "ordinal sites: gone" "FAIL: ordinal-sites: pinned ordinal site gone org/tstrans/x/A.java: mode.ordinal()"
# A site the rail cannot parse fails closed (exit 2, naming file:line), never
# passes as "no site": an indexed receiver, a continuation line, and a line
# mixing a string literal with a comment.
cp "$os/A.orig" "$os/java/org/tstrans/x/A.java"
os_bad() { # <case> <java line> <expected message>
    mkdir -p "$os/bad-$1/org/tstrans/x"
    printf 'class C {\n    void f() {\n%s\n    }\n}\n' "$2" > "$os/bad-$1/org/tstrans/x/C.java"
    : > "$os/bad-$1.tsv"
    expect "ordinal sites: $1 fails closed" 2 env ORDINAL_SITES_JAVA_DIR="$os/bad-$1" ORDINAL_SITES_LIST="$os/bad-$1.tsv" bash "$OS"
    expect_out "ordinal sites: $1" "$3"
}
os_bad indexed '        n(Mode.values()[i].ordinal());' "FAIL: ordinal-sites: org/tstrans/x/C.java:3: cannot parse the receiver of every .ordinal()"
os_bad continuation '            .ordinal());' "FAIL: ordinal-sites: org/tstrans/x/C.java:3: cannot parse the receiver of every .ordinal()"
os_bad string-comment '        n("a//b", mode.ordinal());' "FAIL: ordinal-sites: org/tstrans/x/C.java:3: cannot classify a line mixing a string literal and a comment"
os_bad block-comment '        n(mode.ordinal()); /* was kind.ordinal() */' "FAIL: ordinal-sites: org/tstrans/x/C.java:3: cannot classify a line holding a block-comment delimiter"
# Enums that pass explicit codes leave no site: an empty list passes, and a
# list regenerated from such a tree is empty.
mkdir -p "$os/none/org/tstrans/x"
printf 'class D {\n    int f() { return mode.code(); }\n    // Mode.ordinal() is not passed\n}\n' > "$os/none/org/tstrans/x/D.java"
: > "$os/none.tsv"
expect "ordinal sites: no site and an empty list pass" 0 env ORDINAL_SITES_JAVA_DIR="$os/none" ORDINAL_SITES_LIST="$os/none.tsv" bash "$OS"
expect_out "ordinal sites: none" "ordinal-sites: OK (0 pinned sites)"
printf 'stale\tmode.ordinal()\n' > "$os/none.tsv"
expect "ordinal sites: regenerating a tree with no site" 0 env ORDINAL_SITES_JAVA_DIR="$os/none" ORDINAL_SITES_LIST="$os/none.tsv" bash "$OS" --regen
expect "ordinal sites: the regenerated list is empty" 1 test -s "$os/none.tsv"
printf 'class E {\n    int g() { return mode.ordinal(); }\n}\n' > "$os/none/org/tstrans/x/E.java"
expect "ordinal sites: a site against the empty list fails" 1 env ORDINAL_SITES_JAVA_DIR="$os/none" ORDINAL_SITES_LIST="$os/none.tsv" bash "$OS"
expect_out "ordinal sites: new against empty" "FAIL: ordinal-sites: new ordinal site org/tstrans/x/E.java: mode.ordinal()"

# ---- JVM repository order (scripts/check/jvm/repository-order.sh) ----
# The rail runs ./gradlew --offline twice, with TSTRANS_MAVEN_MIRROR_FIRST
# unset (also when the caller has it set) and set to 1, and compares the
# repository lists its init script makes Gradle print. Here a copy of the rail
# runs in a fixture tree whose ./gradlew is a stub: it logs the switch and the
# arguments it was called with, prints the lists chosen for that switch (only
# when the init script holds, unchanged, the line that prints them) and exits
# with the chosen status. A wrong list in either run fails, a Gradle failure
# fails, a home without the distribution is a SKIP that runs nothing, a tree
# without the JVM build fails, and the rail leaves no temporary file behind.
RO="$DIR/../check/jvm/repository-order.sh"
ro="$tmp/repository-order"
mkdir -p "$ro/tree/scripts/check/jvm" "$ro/tree/bindings/jvm/gradle/wrapper" "$ro/home/wrapper/dists/gradle-9.5.1-bin/x/gradle-9.5.1" "$ro/tmpdir"
cp "$RO" "$ro/tree/scripts/check/jvm/"
echo 'distributionUrl=https\://services.gradle.org/distributions/gradle-9.5.1-bin.zip' > "$ro/tree/bindings/jvm/gradle/wrapper/gradle-wrapper.properties"
cat > "$ro/tree/bindings/jvm/gradlew" <<'STUB'
#!/usr/bin/env bash
printf '%s|%s\n' "${TSTRANS_MAVEN_MIRROR_FIRST-unset}" "$*" >> "$RO_STUB/gradle.log"
case "${TSTRANS_MAVEN_MIRROR_FIRST-}" in 1) w=on ;; *) w=off ;; esac
init=""; prev=""
for a in "$@"; do [ "$prev" != --init-script ] || init="$a"; prev="$a"; done
if [ -n "$init" ] && grep -qxF "    println \"repository-order plugins: \" + s.pluginManagement.repositories.collect { it.name }.join(', ')" "$init"; then
  [ ! -f "$RO_STUB/$w-plugins" ] || echo "repository-order plugins: $(cat "$RO_STUB/$w-plugins")"
fi
if [ -n "$init" ] && grep -qxF "        println \"repository-order project: \" + p.repositories.collect { it.name }.join(', ')" "$init"; then
  [ ! -f "$RO_STUB/$w-project" ] || echo "repository-order project: $(cat "$RO_STUB/$w-project")"
fi
echo "stub gradle output"
exit "$(cat "$RO_STUB/rc")"
STUB
chmod +x "$ro/tree/bindings/jvm/gradlew"
ro_lists() { # <off plugins> <off project> <on plugins> <on project> <gradle status>
    printf '%s\n' "$1" > "$ro/off-plugins"; printf '%s\n' "$2" > "$ro/off-project"
    printf '%s\n' "$3" > "$ro/on-plugins"; printf '%s\n' "$4" > "$ro/on-project"
    echo "$5" > "$ro/rc"; : > "$ro/gradle.log"
}
ro_run() { env -u TSTRANS_MAVEN_MIRROR_FIRST RO_STUB="$ro" GRADLE_USER_HOME="$ro/home" TMPDIR="$ro/tmpdir" "$@" bash "$ro/tree/scripts/check/jvm/repository-order.sh"; }
ro_calls() { tr '\n' ' ' < "$ro/gradle.log"; }
P_OFF="Gradle Central Plugin Repository, MavenRepo, GoogleMavenCentralMirror"; J_OFF="MavenRepo, GoogleMavenCentralMirror"
P_ON="GoogleMavenCentralMirror, Gradle Central Plugin Repository, MavenRepo"; J_ON="GoogleMavenCentralMirror, MavenRepo"
ro_lists "$P_OFF" "$J_OFF" "$P_ON" "$J_ON" 0
expect "repository order: both orders right pass" 0 ro_run
expect_out "repository order: ok" "repository-order: OK (the mirror is last by default and first with TSTRANS_MAVEN_MIRROR_FIRST=1)"
want="unset|--offline --no-daemon -q --init-script $ro/tmpdir/"
case "$(ro_calls)" in
    "$want"*"/order.init.gradle help 1|--offline --no-daemon -q --init-script $ro/tmpdir/"*"/order.init.gradle help ") echo "ok: repository order: two offline calls, unset then 1" ;;
    *) echo "FAIL: repository order: the calls: $(ro_calls)"; fail=1 ;;
esac
expect "repository order: no temporary file is left" 0 test -z "$(ls -A "$ro/tmpdir")"
expect "repository order: a switch the caller set is not the unset run's" 0 ro_run TSTRANS_MAVEN_MIRROR_FIRST=1
case "$(ro_calls)" in unset\|*" 1|"*) echo "ok: repository order: unset first even under the caller's switch" ;; *) echo "FAIL: repository order: the calls: $(ro_calls)"; fail=1 ;; esac
# A settings file that lost its mirror-first site: the switched run lists the default plugins.
ro_lists "$P_OFF" "$J_OFF" "Gradle Central Plugin Repository, MavenRepo" "$J_ON" 0
expect "repository order: a wrong list under the switch fails" 1 ro_run
expect_out "repository order: the switched plugins are named" "FAIL: repository-order: with TSTRANS_MAVEN_MIRROR_FIRST=1 the plugins ask: Gradle Central Plugin Repository, MavenRepo (want: $P_ON)"
# A build file that puts the mirror first without the switch.
ro_lists "$P_OFF" "$J_ON" "$P_ON" "$J_ON" 0
expect "repository order: a wrong list without the switch fails" 1 ro_run
expect_out "repository order: the default project list is named" "FAIL: repository-order: with TSTRANS_MAVEN_MIRROR_FIRST=unset the project asks: $J_ON (want: $J_OFF)"
# A list Gradle did not print at all is a wrong list.
rm "$ro/off-plugins"
expect "repository order: a missing list fails" 1 ro_run
expect_out "repository order: the missing list is named" "FAIL: repository-order: with TSTRANS_MAVEN_MIRROR_FIRST=unset the plugins ask:  (want: $P_OFF)"
# Gradle fails: its output is shown and the rail stops there.
ro_lists "$P_OFF" "$J_OFF" "$P_ON" "$J_ON" 1
expect "repository order: a Gradle failure fails" 1 ro_run
expect_out "repository order: the Gradle failure is named" "FAIL: repository-order: Gradle failed (status 1) with TSTRANS_MAVEN_MIRROR_FIRST=unset"
expect_out "repository order: Gradle's output is shown" "stub gradle output"
cp "$tmp/out" "$ro/failed.out"
expect "repository order: the rail stops at a Gradle failure" 1 grep -q 'the plugins ask' "$ro/failed.out"
expect "repository order: one call before it stops" 0 test "$(wc -l < "$ro/gradle.log" | tr -d ' ')" = 1
# No distribution in the home: SKIP, and Gradle is not called.
ro_lists "$P_OFF" "$J_OFF" "$P_ON" "$J_ON" 0
expect "repository order: no distribution is a SKIP" 0 ro_run GRADLE_USER_HOME="$ro/no-home"
expect_out "repository order: the SKIP says why" "repository-order: SKIP (no Gradle 9.5.1 distribution in $ro/no-home"
expect "repository order: a SKIP calls no Gradle" 1 test -s "$ro/gradle.log"
# A tree without bindings/jvm is not a SKIP: the rail fails.
mkdir -p "$ro/bare/scripts/check/jvm"; cp "$RO" "$ro/bare/scripts/check/jvm/"
expect "repository order: no JVM build fails" 1 env RO_STUB="$ro" GRADLE_USER_HOME="$ro/home" TMPDIR="$ro/tmpdir" bash "$ro/bare/scripts/check/jvm/repository-order.sh"

# ---- release-vm-corpus.sh: a run names its baseline or says it has none ----
# --dry-run prints each stage's command and runs nothing. A run with neither
# --baseline nor --no-baseline is refused, so a release run cannot skip the
# baseline comparison by forgetting the flag.
RVC="$DIR/../interop/release-vm-corpus.sh"
rvc_sha=0123456789abcdef0123456789abcdef01234567
expect "release-vm-corpus: neither --baseline nor --no-baseline is refused" 2 bash "$RVC" "$rvc_sha" --dry-run
expect_out "release-vm-corpus: the refusal" "release-vm-corpus.sh: name the baseline (--baseline DIR) or say there is none (--no-baseline)"
expect "release-vm-corpus: --baseline with --no-baseline is refused" 2 bash "$RVC" "$rvc_sha" --dry-run --baseline "$tmp/base" --no-baseline
expect "release-vm-corpus: --no-baseline runs a sweep without one" 0 bash "$RVC" "$rvc_sha" --dry-run --no-baseline
cp "$tmp/out" "$tmp/rvc-out"
expect_out "release-vm-corpus: the sweep runs" "sweep: "
expect "release-vm-corpus: --no-baseline passes no --baseline to the sweep" 1 grep -q -- '--baseline' "$tmp/rvc-out"
expect "release-vm-corpus: --baseline DIR reaches the sweep" 0 bash "$RVC" "$rvc_sha" --dry-run --baseline "$tmp/base"
expect_out "release-vm-corpus: the sweep line" "--baseline $tmp/base"

# ---- deprecation manifest (scripts/check/repo/deprecations.sh) ----
# A fixture tree with one deprecation per marker the rail defines (a Rust
# attribute, a Java annotation with its Javadoc tag, a Python alias comment,
# a Python warning call, a warning raised from the extension's Rust source)
# and one removed name. The Java class's row covers its deprecated member.
# Each case plants one defect in a fresh copy.
R_DEP="$DIR/../check/repo/deprecations.sh"
dep_tree() {
    local t="$tmp/dep"
    rm -rf "$t"
    mkdir -p "$t/tests/coverage" "$t/crates/tst-demo/src" "$t/bindings/jvm/src/main/java/org/demo" \
        "$t/bindings/python/python/tstrans" "$t/bindings/python/src" "$t/bindings/c/include" \
        "$t/docs/reference" "$t/docs/languages" "$t/docs/guides"
    printf '[workspace.package]\nversion = "0.10.0"\n' > "$t/Cargo.toml"
    printf '[package]\nname = "tst-demo"\n' > "$t/crates/tst-demo/Cargo.toml"
    printf '[package]\nname = "tst-py"\n[lib]\nname = "_native"\n' > "$t/bindings/python/Cargo.toml"
    # The allow, the doc-comment mention and the string are not sites.
    cat > "$t/crates/tst-demo/src/lib.rs" <<'EOF'
#![allow(deprecated)]
pub struct New;

/// The old name of [`New`]; it carried `#[deprecated]` from 0.10.0.
/// It will be removed in 0.12.0.
#[deprecated(since = "0.10.0", note = "renamed to `New`")]
pub type Old = New;

#[allow(deprecated)]
pub fn uses_old(_: Old) {}
EOF
    printf 'pub struct tst_demo::New\npub type tst_demo::Old = tst_demo::New\npub fn tst_demo::uses_old(_: tst_demo::Old)\n' \
        > "$t/crates/tst-demo/public-api.txt"
    cat > "$t/bindings/jvm/src/main/java/org/demo/Old.java" <<'EOF'
package org.demo;

/**
 * The 0.9 name of {@link New}.
 *
 * @deprecated use {@link New}; removed in 0.12.0.
 */
@Deprecated(since = "0.10.0", forRemoval = true)
public final class Old extends New {
    /** @deprecated use {@link New#open}. */
    @Deprecated
    public static Old fromUrl(String url) { return new Old(); }

    @Override
    public String toString() { return "Old"; }
}
EOF
    cat > "$t/bindings/python/python/tstrans/shapes.py" <<'EOF'
"""Shapes. Earlier releases had deprecated aliases that are gone."""
import warnings


class New:
    pass


Old = New  # deprecated alias, remove at 0.12


def old_fn():
    warnings.warn(
        "old_fn() is deprecated and will be removed in 0.12.0; use new_fn()",
        DeprecationWarning,
        stacklevel=2,
    )
EOF
    cat > "$t/bindings/python/src/lib.rs" <<'EOF'
use pyo3::exceptions::PyDeprecationWarning;

fn from_url(py: Python<'_>) -> PyResult<()> {
    // Thing.from_url warns here; removal in 0.12.0.
    PyErr::warn(py, &py.get_type::<PyDeprecationWarning>(), c"use Thing.open", 1)
}
EOF
    printf '/* A header that deprecates nothing. */\nint tst_demo(void);\n' > "$t/bindings/c/include/tstrans.h"
    cat > "$t/CHANGELOG.md" <<'EOF'
# Changelog

## [Unreleased]

### Removed — tst-demo (BREAKING)

- `Gone` is removed: use `New`.

## [0.10.0] — 2026-01-01

### Removed — tst-demo (BREAKING)

- `Older` is removed.
EOF
    cat > "$t/docs/reference/api-stability.md" <<'EOF'
| Package | Module | Why |
|---|---|---|
| tst-demo | (crate) | `Old` was renamed `New` in 0.10.0 and will be removed in 0.12.0; `Gone` was removed in 0.11.0 |
| tst-other | (crate) | its own `Old` was removed in 0.7.0 |
EOF
    cat > "$t/docs/languages/python.md" <<'EOF'
`tstrans.shapes.Old` is a deprecated alias of `New`, to be
removed at 0.12.
EOF
    cat > "$t/tests/coverage/deprecations.toml" <<'EOF'
[[deprecation]]
lang = "rust"
symbol = "tst_demo::Old"
since = "0.10.0"
replacement = "tst_demo::New"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "java"
symbol = "org.demo.Old"
since = "0.10.0"
replacement = "org.demo.New"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.shapes.Old"
since = "0.10.0"
replacement = "tstrans.shapes.New"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.shapes.old_fn"
since = "0.10.0"
replacement = "tstrans.shapes.new_fn"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.shapes.Thing.from_url"
since = "0.10.0"
replacement = "tstrans.shapes.Thing.open"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "rust"
symbol = "tst_demo::Gone"
since = "0.9.0"
replacement = "tst_demo::New"
earliest_removal = "0.11.0"
removed_in = "0.11.0"
EOF
}
dep() { DEPRECATIONS_ROOT="$tmp/dep" bash "$R_DEP"; }
dep_tree
expect "deprecations: a tree whose code, manifest, CHANGELOG and docs agree" 0 dep
expect_out "deprecations: the summary counts what was read" "6 deprecation sites (rust 1, java 2, python 3); 5 live rows, 1 removed rows"
expect_out "deprecations: since is compared" '`since` compared at 2 sites'
expect_out "deprecations: the site strings are compared" "5 removal versions written at sites"
expect_out "deprecations: the docs are compared" "(e) 3 symbol and removal-version passages"
printf '\n#[deprecated(since = "0.10.0", note = "use `New`")]\npub type Unlisted = New;\n' >> "$tmp/dep/crates/tst-demo/src/lib.rs"
expect "deprecations: a #[deprecated] item with no row fails" 1 dep
expect_out "deprecations: the unlisted item" 'crates/tst-demo/src/lib.rs:13: #[deprecated] on `Unlisted` has no live row'
expect_out "deprecations: the row to add" 'lang = "rust", symbol = its full name (it starts with `tst_demo` and ends with `Unlisted`)'
dep_tree
# A `//` inside a string literal is not a comment: the statement holding it
# ends where its parentheses close, and the item below keeps its own name.
printf '\npub fn url() -> String {\n    String::from("udp://239.0.0.1:5004")\n}\n\n#[deprecated(since = "0.10.0", note = "use `New`")]\npub type Later = New;\n' >> "$tmp/dep/crates/tst-demo/src/lib.rs"
expect "deprecations: an item below a string that holds // fails by its own name" 1 dep
expect_out "deprecations: the item below the string" '#[deprecated] on `Later` has no live row'
dep_tree
printf '\n[[deprecation]]\nlang = "rust"\nsymbol = "tst_demo::Phantom"\nsince = "0.10.0"\nreplacement = "tst_demo::New"\nearliest_removal = "0.12.0"\n' \
    >> "$tmp/dep/tests/coverage/deprecations.toml"
expect "deprecations: a live row with no site fails" 1 dep
expect_out "deprecations: the row without a site" "live row tst_demo::Phantom (rust) covers no deprecation site"
dep_tree
plant "$tmp/dep/crates/tst-demo/src/lib.rs" 'since = "0.10.0"' 'since = "0.9.0"'
expect "deprecations: an attribute whose since differs from the row fails" 1 dep
expect_out "deprecations: the since mismatch" 'on `Old` says since = "0.9.0", the row of tst_demo::Old says "0.10.0"'
dep_tree
plant "$tmp/dep/bindings/python/python/tstrans/shapes.py" 'removed in 0.12.0' 'removed in 0.10.0'
expect "deprecations: a warning that promises removal in the workspace version fails" 1 dep
expect_out "deprecations: the broken promise" "bindings/python/python/tstrans/shapes.py:13: DeprecationWarning on \`warnings.warn(\` promises removal in 0.10.0, and the workspace is already 0.10.0"
dep_tree
plant "$tmp/dep/bindings/jvm/src/main/java/org/demo/Old.java" 'removed in 0.12.0' 'removed in 0.13.0'
expect "deprecations: a Javadoc that promises another release than the row fails" 1 dep
expect_out "deprecations: the disagreeing promise" 'on `Old` promises removal in 0.13.0, the row of org.demo.Old says earliest_removal = "0.12.0"'
dep_tree
plant "$tmp/dep/Cargo.toml" '0.10.0' '0.12.0'
expect "deprecations: an earliest_removal equal to the workspace version fails" 1 dep
expect_out "deprecations: the lapsed row" 'tst_demo::Old has earliest_removal = "0.12.0", and the workspace is already 0.12.0'
expect_out "deprecations: a removal behind the workspace needs its release section" "removed row tst_demo::Gone: CHANGELOG.md has no [0.11.0] section, and the workspace is past it (0.12.0)"
dep_tree
printf '\n#[deprecated(since = "0.9.0", note = "use `New`")]\npub type Gone = New;\n' >> "$tmp/dep/crates/tst-demo/src/lib.rs"
expect "deprecations: a removed row whose name is still deprecated in the code fails" 1 dep
expect_out "deprecations: the name that is not gone" 'on `Gone` is still in the code, and its row says removed_in = "0.11.0"'
dep_tree
printf 'pub type tst_demo::Gone = tst_demo::New\n' >> "$tmp/dep/crates/tst-demo/public-api.txt"
expect "deprecations: a removed Rust row still in a public-api baseline fails" 1 dep
expect_out "deprecations: the baseline" "removed row tst_demo::Gone is still a public path in crates/tst-demo/public-api.txt"
dep_tree
plant "$tmp/dep/CHANGELOG.md" '`Gone` is removed' '`Other` is removed'
expect "deprecations: a removed row the CHANGELOG does not list fails" 1 dep
expect_out "deprecations: the missing note" 'CHANGELOG.md [Unreleased] has no `### Removed` heading naming tst-demo whose entry names `Gone`'
# Once the release has its section, the removal is read there and nowhere else.
dep_tree
plant "$tmp/dep/CHANGELOG.md" '^## \[0.10.0\].*' '## [0.11.0] — 2026-02-01'
expect "deprecations: a removal listed under [Unreleased] after its release was cut fails" 1 dep
expect_out "deprecations: the release section" 'CHANGELOG.md [0.11.0] has no `### Removed` heading naming tst-demo whose entry names `Gone`'
dep_tree
plant "$tmp/dep/docs/reference/api-stability.md" 'will be removed in 0.12.0' 'will be removed in 0.13.0'
expect "deprecations: a docs row that promises another release than the manifest fails" 1 dep
expect_out "deprecations: the docs row" 'docs/reference/api-stability.md:3: names tst_demo::Old with removal in 0.13.0, 0.11.0, its row says earliest_removal = "0.12.0"'
dep_tree
plant "$tmp/dep/docs/languages/python.md" 'removed at 0.12' 'removed at 1.0'
expect "deprecations: a docs paragraph wrapped over two lines is read as one" 1 dep
expect_out "deprecations: the docs paragraph" "docs/languages/python.md:1: names tstrans.shapes.Old with removal in 1.0.0"
dep_tree
printf '__attribute__((deprecated)) int tst_old(void);\n' >> "$tmp/dep/bindings/c/include/tstrans.h"
expect "deprecations: a C deprecation marker fails until the rail has a rule" 1 dep
expect_out "deprecations: the C marker" "bindings/c/include/tstrans.h:3: a C deprecation marker"
dep_tree
plant "$tmp/dep/bindings/python/src/lib.rs" 'Thing.from_url warns here' 'This warns'
expect "deprecations: a warning that names no row fails" 1 dep
expect_out "deprecations: the unnamed warning" "bindings/python/src/lib.rs:5: PyDeprecationWarning on \`PyErr::warn("
expect_out "deprecations: how to name it" "the site must name its last component, in the message or in a comment directly above"
dep_tree
rm "$tmp/dep/tests/coverage/deprecations.toml"
expect "deprecations: a missing manifest fails" 1 dep
expect_out "deprecations: the missing manifest" "FAIL: tests/coverage/deprecations.toml: No such file or directory"
dep_tree
printf '[[deprecation]\n' > "$tmp/dep/tests/coverage/deprecations.toml"
expect "deprecations: a manifest that does not parse fails" 1 dep
expect_out "deprecations: the parse error" "FAIL: tests/coverage/deprecations.toml: "
cp "$tmp/out" "$tmp/dep-out"; expect "deprecations: a parse error prints no traceback" 1 grep -q Traceback "$tmp/dep-out"
dep_tree
plant "$tmp/dep/tests/coverage/deprecations.toml" 'earliest_removal = "0.12.0"' 'earliest_removal = "next"'
expect "deprecations: a row whose version is not X.Y.Z fails" 1 dep
expect_out "deprecations: the malformed row" "row 1 (tst_demo::Old): since, earliest_removal and removed_in are versions X.Y.Z"
# No live row is a pass only when the code deprecates nothing, and the
# summary says so; a language whose sources were not found was not checked.
dep_tree
rm "$tmp/dep/bindings/python/src/lib.rs"
printf 'package org.demo;\n\npublic class Old {}\n' > "$tmp/dep/bindings/jvm/src/main/java/org/demo/Old.java"
printf 'pub struct New;\n' > "$tmp/dep/crates/tst-demo/src/lib.rs"
printf 'class New:\n    pass\n' > "$tmp/dep/bindings/python/python/tstrans/shapes.py"
printf '[[deprecation]]\nlang = "rust"\nsymbol = "tst_demo::Gone"\nsince = "0.9.0"\nreplacement = "tst_demo::New"\nearliest_removal = "0.11.0"\nremoved_in = "0.11.0"\n' \
    > "$tmp/dep/tests/coverage/deprecations.toml"
expect "deprecations: no site and no live row passes" 0 dep
expect_out "deprecations: the empty live set is stated" "nothing is deprecated: no site in the code and no live row"
rm -r "$tmp/dep/bindings/jvm"
expect "deprecations: a tree whose Java sources were not found fails" 1 dep
expect_out "deprecations: what was not read" "no java source file was read under bindings/jvm/src/main: its deprecations were not checked"

# An argument's deprecation is its own name: `module.Class.method.arg` in
# Python, `Class.method(types)` in Java. A warning covers a Python argument
# row only when it names the method with its `(` and the argument; a Java
# site only when its parameter types are the row's list; rows that share a
# last component need a site each; a removed argument row is resolved
# against the stub's signature or the class's overloads. A class named as the
# owner in a message (`Receiver.recv_bytes(`) is not the class deprecated.
dep_args() {
    local t="$tmp/dep"
    cat >> "$t/bindings/python/src/lib.rs" <<'EOF'

fn recv_bytes(py: Python<'_>) -> PyResult<()> {
    PyErr::warn(py, &py.get_type::<PyDeprecationWarning>(), c"Receiver.recv_bytes(max_len=...) is deprecated: the argument is ignored; removed in 0.12.0", 1)
}

fn managed_recv_bytes(py: Python<'_>) -> PyResult<()> {
    PyErr::warn(py, &py.get_type::<PyDeprecationWarning>(), c"ManagedReceiver.recv_bytes(max_len=...) is deprecated: the argument is ignored; removed in 0.12.0", 1)
}

fn old_helper(py: Python<'_>) -> PyResult<()> {
    PyErr::warn(py, &py.get_type::<PyDeprecationWarning>(), c"old_helper() is deprecated; removed in 0.12.0", 1)
}
EOF
    cat > "$t/bindings/python/python/tstrans/shapes.pyi" <<'EOF'
class Thing:
    def open(
        self,
        url: str,
        *,
        retries: int = 0,
    ) -> "Thing": ...
EOF
    cat > "$t/bindings/jvm/src/main/java/org/demo/Server.java" <<'EOF'
package org.demo;

public final class Server {
    /**
     * Stops the server.
     *
     * @deprecated the argument is ignored: use {@link #stop()}; removed in 0.12.0.
     */
    @Deprecated(since = "0.10.0", forRemoval = true)
    public void stop(@SuppressWarnings("unused") final long drainMs) {
        nStop();
    }

    // Was also: public void stop(int code) {}
    public void stop() {
        nStop();
    }

    private native void nStop();
}
EOF
    cat > "$t/CHANGELOG.md" <<'EOF'
# Changelog

## [Unreleased]

### Removed — tst-demo (BREAKING)

- `Gone` is removed: use `New`.

### Removed — tst-py (BREAKING)

- `Thing.open(timeout=...)`: the `timeout` argument is removed.
- `tstrans.old.Receiver` is removed: use `tstrans.shells.Receiver`.

### Removed — tst-jni (BREAKING)

- `Server.stop(int)` is removed.
- `Server.restart` is removed.

## [0.10.0] — 2026-01-01

### Removed — tst-demo (BREAKING)

- `Older` is removed.
EOF
    cat >> "$t/tests/coverage/deprecations.toml" <<'EOF'

[[deprecation]]
lang = "python"
symbol = "tstrans.shells.Receiver.recv_bytes.max_len"
since = "0.10.0"
replacement = "tstrans.shells.Receiver.recv_bytes()"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.srt.ManagedReceiver.recv_bytes.max_len"
since = "0.10.0"
replacement = "tstrans.srt.ManagedReceiver.recv_bytes()"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.shapes.util.old_helper"
since = "0.10.0"
replacement = "tstrans.shapes.util.new_helper"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "java"
symbol = "org.demo.Server.stop(long)"
since = "0.10.0"
replacement = "org.demo.Server.stop()"
earliest_removal = "0.12.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.shapes.Thing.open.timeout"
since = "0.9.0"
replacement = "tstrans.shapes.Thing.open(retries=...)"
earliest_removal = "0.11.0"
removed_in = "0.11.0"

[[deprecation]]
lang = "python"
symbol = "tstrans.old.Receiver"
since = "0.9.0"
replacement = "tstrans.shells.Receiver"
earliest_removal = "0.11.0"
removed_in = "0.11.0"

[[deprecation]]
lang = "java"
symbol = "org.demo.Server.stop(int)"
since = "0.9.0"
replacement = "org.demo.Server.stop()"
earliest_removal = "0.11.0"
removed_in = "0.11.0"

[[deprecation]]
lang = "java"
symbol = "org.demo.Server.restart"
since = "0.9.0"
replacement = "org.demo.Server.stop()"
earliest_removal = "0.11.0"
removed_in = "0.11.0"
EOF
}
dep_tree; dep_args
expect "deprecations: argument rows with a site each pass" 0 dep
expect_out "deprecations: the argument sites are counted" "10 deprecation sites (rust 1, java 3, python 6); 9 live rows, 5 removed rows"
expect_out "deprecations: the removed arguments are resolved" "2 removed argument rows resolved"
# Two method rows that share a last component, and one warning naming it:
# each row needs a site of its own.
dep_two_srt_stats() {
    cat >> "$tmp/dep/bindings/python/src/lib.rs" <<'EOF'

fn srt_stats(py: Python<'_>) -> PyResult<()> {
    PyErr::warn(py, &py.get_type::<PyDeprecationWarning>(), c"srt_stats() is deprecated: use socket_stats(); removed in 0.12.0", 1)
}
EOF
    printf '\n[[deprecation]]\nlang = "python"\nsymbol = "%s"\nsince = "0.10.0"\nreplacement = "socket_stats"\nearliest_removal = "0.12.0"\n' \
        tstrans.shells.Receiver.srt_stats tstrans.srt.ManagedReceiver.srt_stats >> "$tmp/dep/tests/coverage/deprecations.toml"
}
dep_tree; dep_args; dep_two_srt_stats
expect "deprecations: two rows sharing a last component with one site fail" 1 dep
expect_out "deprecations: the row left without a site" "live row tstrans.srt.ManagedReceiver.srt_stats (python) shares its last component \`srt_stats\` with tstrans.shells.Receiver.srt_stats"
# A stub's deprecated method is the shells row's site; the warning then serves
# the other row, whatever the order the rows are tried in.
dep_stats_stub() { # <name of the deprecated def>
    printf 'from typing_extensions import deprecated\n\nclass Receiver:\n    @deprecated("use socket_stats(); removed in 0.12.0")\n    def %s(self) -> int: ...\n' "$1" \
        > "$tmp/dep/bindings/python/python/tstrans/shells.pyi"
}
dep_tree; dep_args; dep_two_srt_stats; dep_stats_stub srt_stats
expect "deprecations: rows sharing a last component get a site each when one exists" 0 dep
dep_tree; dep_args; dep_two_srt_stats; dep_stats_stub other_stats
expect "deprecations: a stub def of another name is no site of the row" 1 dep
expect_out "deprecations: the row still left without a site" "live row tstrans.srt.ManagedReceiver.srt_stats (python) shares its last component \`srt_stats\`"
# A message naming two qualified calls is the site of the first one's row.
dep_tree; dep_args
plant "$tmp/dep/bindings/python/src/lib.rs" 'PyErr::warn(.*c"ManagedReceiver.*' 'Ok(())'
plant "$tmp/dep/bindings/python/src/lib.rs" 'c"Receiver.recv_bytes(max_len=...)' 'c"Receiver.recv_bytes(max_len=...) like ManagedReceiver.recv_bytes(max_len=...)'
expect "deprecations: a message naming two calls covers the first one's row only" 1 dep
expect_out "deprecations: the second call's row" "live row tstrans.srt.ManagedReceiver.recv_bytes.max_len (python) covers no deprecation site"
# A warning names its own class and method: one that names the method alone,
# or another class's, is no row's site.
dep_tree; dep_args
plant "$tmp/dep/bindings/python/src/lib.rs" 'c"ManagedReceiver.recv_bytes(' 'c"recv_bytes('
expect "deprecations: a warning that names the method without its class is not its site" 1 dep
expect_out "deprecations: the row whose warning names no class" "live row tstrans.srt.ManagedReceiver.recv_bytes.max_len (python) covers no deprecation site"
dep_tree; dep_args
plant "$tmp/dep/bindings/python/src/lib.rs" 'c"ManagedReceiver.recv_bytes(' 'c"ManagedSender.recv_bytes('
expect "deprecations: a warning that names the argument of another class is not its site" 1 dep
expect_out "deprecations: the row of the class the warning does not name" "live row tstrans.srt.ManagedReceiver.recv_bytes.max_len (python) covers no deprecation site"
dep_tree; dep_args
plant "$tmp/dep/bindings/python/src/lib.rs" 'c"ManagedReceiver.recv_bytes(' 'c"Receiver.recv_bytes('
expect "deprecations: a warning that names another class's method is not its site" 1 dep
expect_out "deprecations: the row of the class no warning names" "live row tstrans.srt.ManagedReceiver.recv_bytes.max_len (python) covers no deprecation site"
dep_tree; dep_args
plant "$tmp/dep/bindings/python/src/lib.rs" 'c"Receiver.recv_bytes(max_len=...)' 'c"Receiver.recv_bytes: max_len'
expect "deprecations: a warning that names the argument but not the method call fails" 1 dep
expect_out "deprecations: the warning that names no method call" "bindings/python/src/lib.rs:9: PyDeprecationWarning on"
expect_out "deprecations: is covered by no argument row" "has no live row"
dep_tree; dep_args
printf 'package org.demo;\n\npublic final class Server {\n    public void stop(long drainMs) {}\n\n    /** @deprecated use {@link #stop(long)}; removed in 0.12.0. */\n    @Deprecated(since = "0.10.0", forRemoval = true)\n    public void stop() {}\n}\n' \
    > "$tmp/dep/bindings/jvm/src/main/java/org/demo/Server.java"
expect "deprecations: @Deprecated on the overload the row does not name fails" 1 dep
expect_out "deprecations: the row of the other overload" "live row org.demo.Server.stop(long) (java) covers no deprecation site"
expect_out "deprecations: the overload with no row" "Server.java:8: @Deprecated on \`stop\` has no live row"
dep_tree; dep_args
plant "$tmp/dep/bindings/python/python/tstrans/shapes.pyi" 'retries: int = 0,' 'retries: int = 0,\
        timeout: float = 1.0,'
expect "deprecations: a removed argument still in the stub's signature fails" 1 dep
expect_out "deprecations: the argument that is not gone" "removed row tstrans.shapes.Thing.open.timeout: bindings/python/python/tstrans/shapes.pyi still gives Thing.open a parameter \`timeout\`"
dep_tree; dep_args
plant "$tmp/dep/bindings/jvm/src/main/java/org/demo/Server.java" '    private native void nStop();' '    public void stop(int code) {}\
\
    private native void nStop();'
expect "deprecations: a removed Java overload still declared fails" 1 dep
expect_out "deprecations: the overload that is not gone" "removed row org.demo.Server.stop(int): bindings/jvm/src/main/java/org/demo/Server.java still declares stop(int)"
dep_tree; dep_args
rm "$tmp/dep/bindings/python/python/tstrans/shapes.pyi"
expect "deprecations: a removed Python argument row with no stub to read fails" 1 dep
expect_out "deprecations: the missing stub" "removed row tstrans.shapes.Thing.open.timeout: no stub for tstrans.shapes"
dep_tree; dep_args
plant "$tmp/dep/bindings/jvm/src/main/java/org/demo/Server.java" '    private native void nStop();' '    public void restart() {}\
\
    private native void nStop();'
expect "deprecations: a removed Java method still declared fails" 1 dep
expect_out "deprecations: the method that is not gone" "removed row org.demo.Server.restart: bindings/jvm/src/main/java/org/demo/Server.java still declares restart"
# A stub's deprecated overload, in the row's class and naming the argument as
# a parameter, is that argument's site.
dep_shells_stub() { # <class> <parameter>
    cat > "$tmp/dep/bindings/python/python/tstrans/shells.pyi" <<EOF
from typing import overload
from typing_extensions import deprecated

class $1:
    @overload
    @deprecated("max_len is ignored; removed in 0.12.0")
    def recv_bytes(self, $2: int) -> bytes: ...
    @overload
    def recv_bytes(self) -> bytes: ...
EOF
    plant "$tmp/dep/bindings/python/src/lib.rs" 'PyErr::warn(.*c"Receiver.*' 'Ok(())'
}
dep_tree; dep_args; dep_shells_stub Receiver max_len
expect "deprecations: a stub overload naming the argument is that argument's site" 0 dep
dep_tree; dep_args; dep_shells_stub Receiver size
expect "deprecations: a stub overload without the argument is not its site" 1 dep
expect_out "deprecations: the row without its overload" "live row tstrans.shells.Receiver.recv_bytes.max_len (python) covers no deprecation site"
dep_tree; dep_args; dep_shells_stub Other max_len
expect "deprecations: a stub overload in another class is not the argument's site" 1 dep
expect_out "deprecations: the overload of the other class" "shells.pyi:7: @deprecated on \`recv_bytes\` has no live row"
# Java: the overload must be declared in the row's class, not in a class
# nested in its file.
dep_tree; dep_args
printf 'package org.demo;\n\npublic final class Server {\n    public void stop(long drainMs) {}\n\n    public static final class Inner {\n        /** @deprecated use {@link #stop()}; removed in 0.12.0. */\n        @Deprecated(since = "0.10.0", forRemoval = true)\n        public void stop(long drainMs) {}\n    }\n}\n' \
    > "$tmp/dep/bindings/jvm/src/main/java/org/demo/Server.java"
expect "deprecations: a deprecated overload of a nested class is not the outer class's" 1 dep
expect_out "deprecations: the outer class's row" "live row org.demo.Server.stop(long) (java) covers no deprecation site"

# ---- doc-snippets: a marked snippet that does not compile fails -------------
DS="$DIR/../check/repo/doc-snippets.sh"
mkdir -p "$tmp/ds/inc"
printf 'int tst_ok(void);\n' > "$tmp/ds/inc/tstrans.h"
printf '<!-- compile: c-statements -->\n```c\nint a = tst_ok();\n```\n' > "$tmp/ds/good.md"
printf '<!-- compile: c-statements -->\n```c\nint a = tst_gone();\n```\n' > "$tmp/ds/bad.md"
printf '```c\nint a = tst_gone();\n```\n' > "$tmp/ds/unmarked.md"
printf '<!-- compile: c-statements -->\n\n```c\nint a;\n```\n' > "$tmp/ds/nofence.md"
expect "doc-snippets: no input is a SKIP, not a failure" 0 bash "$DS"
expect_out "doc-snippets: the skip is stated" "doc-snippets: SKIP"
expect "doc-snippets: a marked C snippet that compiles passes" 0 env DOC_SNIPPETS_PAGE="$tmp/ds/good.md" bash "$DS" c "$tmp/ds/inc"
expect "doc-snippets: a marked C snippet that calls a missing function fails" 1 env DOC_SNIPPETS_PAGE="$tmp/ds/bad.md" bash "$DS" c "$tmp/ds/inc"
expect "doc-snippets: a page with no marked snippet fails (nothing compiled)" 1 env DOC_SNIPPETS_PAGE="$tmp/ds/unmarked.md" bash "$DS" c "$tmp/ds/inc"
expect_out "doc-snippets: the empty page is named" "no marked c snippet found"
expect "doc-snippets: a marker without its fence fails" 1 env DOC_SNIPPETS_PAGE="$tmp/ds/nofence.md" bash "$DS" c "$tmp/ds/inc"
if command -v javac >/dev/null 2>&1; then
    # the wrapper imports every org.tstrans package it names: stand-ins make them exist
    mkdir -p "$tmp/ds/stub" "$tmp/ds/cp"
    for pkg in "" .codec .hls .io .klv .mpegts .pipeline; do
        printf 'package org.tstrans%s;\nclass Stub {}\n' "$pkg" > "$tmp/ds/stub/Stub${pkg//./_}.java"
    done
    javac -d "$tmp/ds/cp" "$tmp/ds"/stub/*.java
    printf '<!-- compile: java-statements -->\n```java\nint a = 1;\n```\n' > "$tmp/ds/good-j.md"
    printf '<!-- compile: java-statements -->\n```java\nint a = Nope.call();\n```\n' > "$tmp/ds/bad-j.md"
    expect "doc-snippets: a marked Java snippet that compiles passes" 0 env DOC_SNIPPETS_PAGE="$tmp/ds/good-j.md" bash "$DS" java "$tmp/ds/cp"
    expect "doc-snippets: a marked Java snippet with a missing class fails" 1 env DOC_SNIPPETS_PAGE="$tmp/ds/bad-j.md" bash "$DS" java "$tmp/ds/cp"
else
    echo "skip: doc-snippets java cases (no javac)"
fi

# ---- unredacted URLs (scripts/check/rust/no-unredacted-url.sh) ----
R_NRU="$DIR/../check/rust/no-unredacted-url.sh"
mkdir -p "$tmp/nru"
nru() { REDACT_SCAN_DIRS="$tmp/nru" bash "$R_NRU"; }
printf 'fn f(url: &str) {\n    let shown = redact_url(url);\n    eprintln!("open {shown}");\n}\n' > "$tmp/nru/a.rs"
expect "unredacted urls: a redacted site passes" 0 nru
printf 'fn f(url: &str) {\n    eprintln!("open {url}");\n}\n' > "$tmp/nru/a.rs"
expect "unredacted urls: an inline {url} fails" 1 nru
expect_out "unredacted urls: the site is named" "a.rs:2:"
printf 'fn f(url: &str) {\n    eprintln!("open {}", url);\n}\n' > "$tmp/nru/a.rs"
expect "unredacted urls: a positional url argument fails" 1 nru
printf 'fn f(url: &str) {\n    let shown = redact_url(url);\n    eprintln!("open {url}");\n}\n' > "$tmp/nru/a.rs"
expect "unredacted urls: a redact_url on the line above does not excuse an inline {url}" 1 nru
printf 'fn f(url: &str) {\n    eprintln!("open {url}", url = redact_url(url));\n}\n' > "$tmp/nru/a.rs"
expect "unredacted urls: a redact_url on the same line excuses the site" 0 nru
expect "unredacted urls: a scan dir that does not exist fails" 1 env REDACT_SCAN_DIRS="$tmp/nru $tmp/nru-gone" bash "$R_NRU"
expect_out "unredacted urls: the missing dir is named" "nru-gone"

# ---- the advisory-db pin (scripts/check/repo/advisory-db-pin.sh) ----
# Empty or one 40-hex commit; a set pin passes (a freeze sets it on main).
R_ADP="$DIR/../check/repo/advisory-db-pin.sh"
mkdir -p "$tmp/adp"
adp() { ADVISORY_DB_PIN="$tmp/adp/pin.toml" bash "$R_ADP"; }
expect "advisory-db pin: this tree's pin file passes" 0 bash "$R_ADP"
printf '# header\nrev = ""\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: an empty pin passes" 0 adp
printf '# header\nrev = "0123456789abcdef0123456789abcdef01234567"\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: a 40-hex pin passes" 0 adp
printf '# header\nrev = "0123456"\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: a short commit fails" 1 adp
expect_out "advisory-db pin: the bad value is named" "'0123456'"
printf '# header\nrev = "0123456789abcdef0123456789abcdef0123456"\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: a 39-hex commit fails" 1 adp
printf '# header\nrev = "0123456789abcdef0123456789abcdef012345678"\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: a 41-hex commit fails" 1 adp
printf '# header\nrev = "0123456789ABCDEF0123456789ABCDEF01234567"\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: an upper-case commit fails" 1 adp
printf '# header\nrev = "main"\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: a branch name fails" 1 adp
printf '# header\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: a file without a rev line fails" 1 adp
printf 'rev = ""\nrev = ""\n' > "$tmp/adp/pin.toml"
expect "advisory-db pin: two rev lines fail" 1 adp
rm "$tmp/adp/pin.toml"
expect "advisory-db pin: a missing pin file fails" 1 adp

# ---- JVM cancel handles are closed (scripts/check/jvm/cancel-handle-closed.sh) ----
# Every `.cancelHandle()` / `::cancelHandle` in the JVM tests is closed by a try
# header, a closing helper, an immediate close, a return, or carries a reason;
# any other site fails naming file:line. A `.cancelHandle()` inside a string or a comment is
# not a site; a tree with no site at all fails closed.
CH="$DIR/../check/jvm/cancel-handle-closed.sh"
ch="$tmp/cancel-handles"; mkdir -p "$ch/ok/org/x" "$ch/leak/org/x" "$ch/none/org/x" "$ch/empty"
cat > "$ch/ok/org/x/A.java" <<'JAVA'
class A {
    void f(Rx rx, Cleanup c) throws Exception {
        try (CancelHandle h = rx.cancelHandle()) { h.cancel(); }
        try (Receiver r = open("srt://127.0.0.1:1");
             CancelHandle h = r.cancelHandle()) { h.cancel(); }
        try (Watchdog w = new Watchdog(rx.cancelHandle(), 10)) { }
        try (Parked p = new ShellPeers.Parked(rx, rx.cancelHandle(), "x", () -> null)) { }
        CancelHandle k = c.add(rx.cancelHandle());
        cancelNow(() -> rx.cancelHandle());
        rx.cancelHandle().close();
        this.rescue = rx.cancelHandle(); // cancel-handle: closed in close()
        // cancel-handle: the watchdog closes it
        this(rx.shell(), rx.cancelHandle());
        // a comment naming rx.cancelHandle() is not a site
        String s = "rx.cancelHandle()";
        cancelNow(rx::cancelHandle);
        assertThrows(IllegalStateException.class, rx::cancelHandle);
        c.add(within(1, "x", rx::cancelHandle));
        String u = "srt://127.0.0.1:1"; try (CancelHandle h = rx.cancelHandle()) { }
        try (Receiver r = open("srt://127.0.0.1:1");
             // a comment between two resources: the header goes on
             CancelHandle h = r.cancelHandle()) { h.cancel(); }
    }
    @Override public CancelHandle cancelHandle() { return s.cancelHandle(); }
    public CancelHandle cancelHandle() throws Exception {
        return inner.cancelHandle();
    }
}
JAVA
expect "cancel handles: every closing form passes" 0 env CANCEL_HANDLE_JAVA_DIR="$ch/ok" bash "$CH"
expect_out "cancel handles: strings and comments are not sites, a // in a string is no comment" "all 16 cancelHandle sites"
cat > "$ch/leak/org/x/B.java" <<'JAVA'
class B {
    void f(Rx rx) {
        CancelHandle h = rx.cancelHandle();
        rx.cancelHandle().cancel();
        keep(rx.cancelHandle());
        CancelHandle m = rx.cancelHandle(); // cancel-handle:
        try (CancelHandle ok = rx.cancelHandle()) { }
        keep.add(rx.cancelHandle());
        Optional.of(rx).map(Receiver::cancelHandle);
        Supplier<CancelHandle> s = () -> { return rx.cancelHandle(); };
    }
    static CancelHandle grab(Rx r) { return r.cancelHandle(); }
}
JAVA
expect "cancel handles: unclosed sites fail" 1 env CANCEL_HANDLE_JAVA_DIR="$ch/leak" bash "$CH"
expect_out "cancel handles: a local" "FAIL: cancel-handle-closed: org/x/B.java:3: CancelHandle h = rx.cancelHandle();"
expect_out "cancel handles: an inline temporary" "FAIL: cancel-handle-closed: org/x/B.java:4: rx.cancelHandle().cancel();"
expect_out "cancel handles: an argument to anything else" "FAIL: cancel-handle-closed: org/x/B.java:5: keep(rx.cancelHandle());"
expect_out "cancel handles: a marker without a reason" "FAIL: cancel-handle-closed: org/x/B.java:6:"
expect_out "cancel handles: a list is not a Cleanup" "FAIL: cancel-handle-closed: org/x/B.java:8: keep.add(rx.cancelHandle());"
expect_out "cancel handles: a method reference to anything else" "FAIL: cancel-handle-closed: org/x/B.java:9: Optional.of(rx).map(Receiver::cancelHandle);"
expect_out "cancel handles: a lambda returning a handle" "FAIL: cancel-handle-closed: org/x/B.java:10: Supplier<CancelHandle> s = () -> { return rx.cancelHandle(); };"
expect_out "cancel handles: a helper of another name returning a handle" "FAIL: cancel-handle-closed: org/x/B.java:12: static CancelHandle grab(Rx r) { return r.cancelHandle(); }"
expect_out "cancel handles: the count" "8 of 9 cancelHandle sites are never closed"
printf 'class C {\n    void f() { }\n}\n' > "$ch/none/org/x/C.java"
expect "cancel handles: a tree with no site fails closed" 2 env CANCEL_HANDLE_JAVA_DIR="$ch/none" bash "$CH"
expect "cancel handles: a tree with no Java file fails closed" 2 env CANCEL_HANDLE_JAVA_DIR="$ch/empty" bash "$CH"
expect "cancel handles: a missing root fails closed" 2 env CANCEL_HANDLE_JAVA_DIR="$ch/absent" bash "$CH"

# ---- getters that never wait (same script, check 3) ------------------------
# The listed getters take no lock and no slot and keep the GIL, in their own
# body and in a method of their type they call; a listed getter that is not
# found fails. A synthetic tree holds the four files check 3 reads.
nw="$tmp/nw/bindings/python/src"
mkdir -p "$nw/shells" "$nw/srt" "$nw/hls" "$nw/rtp"
for t in PyMuxSender:shells/mux_sender.rs PyManagedMuxSender:srt/managed_convenience.rs; do
    {
        echo "impl ${t%%:*} {"
        for k in video klv audio subtitle data; do
            printf '    fn %s_handle(&self) -> Option<H> {\n        self.owned.open_snapshot().and_then(get_%s).map(H)\n    }\n' "$k" "$k"
        done
        echo "}"
    } > "$nw/${t#*:}"
done
cat > "$nw/hls/mux_publisher.rs" <<'EOF'
impl PyMuxPublisher {
    fn stats(&self, py: Python<'_>) -> PyResult<S> {
        if self.finished.load(Ordering::Acquire) {
            return Err(gone(py));
        }
        Ok(S::from(&self.stats.stats()))
    }
    fn locked_stats(&self, py: Python<'_>) -> PyResult<S> {
        self.with_inner(py)
    }
}
EOF
cat > "$nw/rtp/push.rs" <<'EOF'
impl PyRtspPushSession {
    fn stats(&self) -> S {
        S::from(&self.stats.stats())
    }
    fn end_reason(&self) -> Option<E> {
        self.stats.end_reason()
    }
    fn end_detail(&self) -> Option<String> {
        self.stats.end_reason().map(detail)
    }
    fn close_outcome(&self, py: Python<'_>) -> Option<O> {
        self.stats.close_outcome()
    }
}
EOF
expect "never-wait getters: a tree that keeps the rule passes" 0 env SG_ONLY_NEVER_WAIT=1 SG_NEVER_WAIT_ROOT="$tmp/nw" bash "$SG"
cp -R "$tmp/nw" "$tmp/nw-lock"
plant "$tmp/nw-lock/bindings/python/src/hls/mux_publisher.rs" 'Ok(S::from(.self.stats.stats()))' 'self.with_inner(py)'
expect "never-wait getters: stats() taking the shell's lock is caught" 1 env SG_ONLY_NEVER_WAIT=1 SG_NEVER_WAIT_ROOT="$tmp/nw-lock" bash "$SG"
expect_out "never-wait getters: the lock is named" "FAIL: PyMuxPublisher::stats"
cp -R "$tmp/nw" "$tmp/nw-helper"
plant "$tmp/nw-helper/bindings/python/src/hls/mux_publisher.rs" 'Ok(S::from(.self.stats.stats()))' 'self.locked_stats(py)'
expect "never-wait getters: a lock in a method the getter calls is caught" 1 env SG_ONLY_NEVER_WAIT=1 SG_NEVER_WAIT_ROOT="$tmp/nw-helper" bash "$SG"
cp -R "$tmp/nw" "$tmp/nw-renamed"
plant "$tmp/nw-renamed/bindings/python/src/shells/mux_sender.rs" 'fn audio_handle' 'fn audio_handle_renamed'
expect "never-wait getters: a renamed getter fails as not found" 1 env SG_ONLY_NEVER_WAIT=1 SG_NEVER_WAIT_ROOT="$tmp/nw-renamed" bash "$SG"
expect_out "never-wait getters: the missing getter is named" "PyMuxSender::audio_handle not found"
cp -R "$tmp/nw" "$tmp/nw-gil"
plant "$tmp/nw-gil/bindings/python/src/rtp/push.rs" 'self.stats.close_outcome()' 'allow_threads_parking(py, read)'
expect "never-wait getters: a getter releasing the GIL is caught" 1 env SG_ONLY_NEVER_WAIT=1 SG_NEVER_WAIT_ROOT="$tmp/nw-gil" bash "$SG"
expect_out "never-wait getters: the GIL release is named" "FAIL: PyRtspPushSession::close_outcome"

expect "getter rail: both narrowing switches at once run nothing and fail" 2 env SG_ONLY_LOCKS=1 SG_ONLY_NEVER_WAIT=1 bash "$SG"
expect_out "getter rail: the refusal says why" "would run no check"

if [[ "$fail" == 0 ]]; then echo "self-test: ALL OK"; fi
exit "$fail"
