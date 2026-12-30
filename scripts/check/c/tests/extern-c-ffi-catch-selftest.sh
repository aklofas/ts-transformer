#!/usr/bin/env bash
# Self-test for extern-c-ffi-catch-coverage.sh: the rail must flag exactly the
# violation functions of the fixtures (entry points, and generic bodies in a
# file named transport_impls.rs*) and pass the clean ones.
set -uo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
RAIL="$HERE/../extern-c-ffi-catch-coverage.sh"
FIXTURE="$HERE/ffi-catch-fixtures/violations.rs.txt"
GENERIC_FIXTURE="$HERE/ffi-catch-fixtures/transport_impls.rs.txt"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

bash "$RAIL" "$FIXTURE" "$GENERIC_FIXTURE" >"$tmp/out" 2>&1
rc=$?
fail=0

if [ "$rc" != 1 ]; then
    echo "FAIL: the rail exited $rc on the fixture (want 1)"
    fail=1
fi
for want in tst_fix_slice_before tst_fix_format_before tst_fix_call_after tst_fix_head_call \
    tst_fix_chain_after tst_fix_arith_tail tst_fix_index_head tst_fix_arith_head tst_fix_bad_default \
    tst_fix_forward_arg fix_generic_slice_before fix_generic_write_before; do
    if grep -q "^OUTSIDE: $want " "$tmp/out"; then echo "ok: $want is flagged"
    else echo "FAIL: $want is not flagged"; fail=1; fi
done
for want in tst_fix_comment_only fix_generic_forward_only; do
    if grep -q "^MISSING: $want " "$tmp/out"; then echo "ok: $want is reported missing"
    else echo "FAIL: $want is not reported missing"; fail=1; fi
done
for clean in tst_fix_clean tst_fix_literals_clean tst_fix_forward_clean fix_generic_clean fix_generic_slot_clean; do
    if grep -q "$clean" "$tmp/out"; then
        echo "FAIL: $clean is flagged"
        fail=1
    else
        echo "ok: $clean passes"
    fi
done
if grep -q '^UNPARSED' "$tmp/out"; then echo "FAIL: a fixture body was not parsed"; fail=1; fi
got=$(grep -c '^OUTSIDE: ' "$tmp/out")
if [ "$got" != 12 ]; then
    echo "FAIL: $got offenders reported (want exactly 12, one per violation function)"
    fail=1
fi
[ "$fail" = 0 ] || sed 's/^/    /' "$tmp/out"
exit "$fail"
