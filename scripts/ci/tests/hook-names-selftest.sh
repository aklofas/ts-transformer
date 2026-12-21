#!/usr/bin/env bash
# Self-test of the binary scan of bindings/python/tests/_builders/hook_names.py
# (`absent-in`, which the wheel jobs run on every wheel, and `present-in`, its
# positive control on the hooks build): stand-in extension binaries and wheels
# with and without the test-only names and the test hook marker.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
CHECK="$ROOT/bindings/python/tests/_builders/hook_names.py"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
if python3 -c '' >/dev/null 2>&1; then py=python3; else py=python; fi

fail() { echo "FAIL: $*"; echo "--- out"; cat "$TMP/out" 2>/dev/null || true; exit 1; }
run() { set +e; "$py" -I "$CHECK" "$@" > "$TMP/out" 2>&1; rc=$?; set -e; }
expect_rc() { [ "$rc" -eq "$1" ] || fail "$2: rc=$rc, want $1"; }
has() { grep -qF -- "$1" "$TMP/out" || fail "$2: output lacks '$1'"; }

# Stand-in binaries: an ELF magic, then each name NUL-terminated as PyO3
# stores a function's name; `marker` appends the bytes a build with
# tst-webrtc's test hooks holds.
names="$("$py" -I - "$CHECK" <<'PY'
import importlib.util, sys
spec = importlib.util.spec_from_file_location("hook_names", sys.argv[1])
m = importlib.util.module_from_spec(spec)
spec.loader.exec_module(m)
print(" ".join(n.rsplit(".", 1)[1] for n in m.EXPECTED))
PY
)"
[ -n "$names" ] || fail "no EXPECTED names read from $CHECK"
mkbin() { # mkbin <path> <name...>
  local out="$1"; shift
  printf '\177ELF' > "$out"
  local s; for s in "$@"; do printf '\0%s\0' "$s" >> "$out"; done
}
marker() { printf '\200tsthookthreadpanic\0' >> "$1"; }
mkwhl() { # mkwhl <wheel> <binary>
  "$py" -I - "$1" "$2" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as z:
    z.writestr("tstrans/__init__.py", b"")
    z.write(sys.argv[2], "tstrans/_native.abi3.so")
PY
}

# shellcheck disable=SC2086 # one argument per name
mkbin "$TMP/plain.so" PyInit__native redact_url
# shellcheck disable=SC2086
mkbin "$TMP/hooks.so" PyInit__native $names; marker "$TMP/hooks.so"
cp "$TMP/plain.so" "$TMP/marker.so"; marker "$TMP/marker.so"
# shellcheck disable=SC2086
mkbin "$TMP/names-only.so" PyInit__native $names
mkwhl "$TMP/plain.whl" "$TMP/plain.so"
mkwhl "$TMP/marker.whl" "$TMP/marker.so"

# --- absent-in: what the wheel jobs run -------------------------------------
run absent-in "$TMP/plain.so" "$TMP/plain.whl"
expect_rc 0 "a plain binary and wheel"
has "0 of " "a plain binary"
has "no test hook marker" "a plain binary"
run absent-in "$TMP/hooks.so"
expect_rc 1 "the hooks build"
has "test-only names in" "the hooks build"
run absent-in "$TMP/marker.so"
expect_rc 1 "a binary with no test-only name but the test hook marker"
has "the test hook marker" "a binary with no test-only name but the test hook marker"
run absent-in "$TMP/plain.whl" "$TMP/marker.whl"
expect_rc 1 "a wheel whose binary holds the test hook marker"
has "marker.whl" "the wheel is named"
echo "PASS: absent-in"

# --- present-in: the positive control on the hooks build --------------------
run present-in "$TMP/hooks.so"
expect_rc 0 "the hooks build"
has "the test hook marker" "the hooks build"
run present-in "$TMP/names-only.so"
expect_rc 1 "a hooks build without the test hook marker"
has "no test hook marker" "a hooks build without the test hook marker"
run present-in "$TMP/marker.so"
expect_rc 1 "the marker without the test-only names"
has "missing from" "the marker without the test-only names"
run present-in "$TMP/plain.so"
expect_rc 1 "a plain binary"
echo "PASS: present-in"
echo "hook-names selftest: all cases passed"
