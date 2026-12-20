#!/usr/bin/env bash
# Self-test for soak.sh's teardown: a reused --outdir may hold an earlier
# run's soak-results.json and archive-row.json, and neither may pass for
# this run's. The lines run are soak.sh's own, from the judge's banner to
# the end of the archive row, under soak.sh's shell options; the judge and
# `report soak-row` are a stub binary.
set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SOAK=$HERE/../soak.sh
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
fail=0

# soak.sh's teardown: from the judge's banner up to the summary's `{`.
awk '/^echo "soak: generating soak-results.json..." >&2$/ { on = 1 }
  on && /^\{$/ { exit }
  on { print }' "$SOAK" >"$WORK/teardown.sh"
if ! grep -q '^"\$BIN" "\${REPORT_ARGS\[@\]}" || REPORT_RC=\$?$' "$WORK/teardown.sh" ||
  ! grep -q '"\$BIN" report soak-row' "$WORK/teardown.sh"; then
  echo "FAIL: soak.sh's teardown (the judge and the archive row) was not found"
  exit 1
fi

# The stub: `report soak ... --out F` exits STUB_JUDGE_RC and writes F unless
# that is 2; `report soak-row --dir D --out F` writes a row from
# D/soak-results.json, as the real one reads it, and exits 2 without one.
cat >"$WORK/bin" <<'STUB'
#!/usr/bin/env bash
echo "$*" >>"$STUB_CALLS"
args=("$@") dir="" out=""
for ((i = 0; i < ${#args[@]}; i++)); do
  case "${args[i]}" in
    --dir) dir=${args[i + 1]} ;;
    --out) out=${args[i + 1]} ;;
  esac
done
case "$1 $2" in
  "report soak")
    [[ "$STUB_JUDGE_RC" -eq 2 ]] || printf '{"run": "this"}' >"$out"
    exit "$STUB_JUDGE_RC"
    ;;
  "report soak-row")
    [[ -f "$dir/soak-results.json" ]] || { echo "read $dir/soak-results.json: not found" >&2; exit 2; }
    { printf '{"row_of": '; cat "$dir/soak-results.json"; printf '}\n'; } >"$out"
    exit 0
    ;;
esac
exit 9
STUB
chmod +x "$WORK/bin"

# teardown <judge exit>: soak.sh's lines in an outdir holding an earlier
# run's results and row. Leaves the output in $out, the outdir in $dir.
teardown() {
  dir=$WORK/out-$1
  mkdir -p "$dir"
  echo '{"run": "earlier"}' >"$dir/soak-results.json"
  echo '{"row_of": {"run": "earlier"}}' >"$dir/archive-row.json"
  : >"$WORK/calls"
  out=$(OUTDIR=$dir BIN=$WORK/bin RSS_CSV=$dir/rss.csv OUTAGE_PERIOD_S=14400 RSS_SLOPE_THRESHOLD=200 \
    RTSP_PUBLISH=1 RTSP_PUBLISH_ES=1 WHEP=1 SOAK_ENDED_UTC=2026-12-20T10:00:00Z \
    STUB_JUDGE_RC=$1 STUB_CALLS=$WORK/calls \
    bash -c 'set -euo pipefail; source "$1"; echo "teardown ended: REPORT_RC=$REPORT_RC"' _ \
    "$WORK/teardown.sh" 2>&1)
}

teardown 2
if [[ "$out" != *"teardown ended: REPORT_RC=2"* || -e "$dir/soak-results.json" || -e "$dir/archive-row.json" ]]; then
  echo "FAIL: a judge that wrote nothing (exit 2) must leave no results and no row:"
  echo "$out" | sed 's/^/    /'
  ls "$dir" | sed 's/^/    left: /'
  fail=1
else
  echo "ok: a judge that wrote nothing leaves neither the earlier run's results nor its row"
fi
if grep -q '^report soak-row ' "$WORK/calls" || [[ "$out" == *"no archive-row.json"* ]]; then
  echo "FAIL: after a judge that wrote nothing, report soak-row must not run:"
  sed 's/^/    call: /' "$WORK/calls"
  echo "$out" | sed 's/^/    /'
  fail=1
else
  echo "ok: after a judge that wrote nothing, report soak-row does not run"
fi

for rc in 0 1; do
  teardown "$rc"
  if [[ "$out" != *"teardown ended: REPORT_RC=$rc"* ||
    "$(cat "$dir/archive-row.json" 2>/dev/null)" != '{"row_of": {"run": "this"}}' ]]; then
    echo "FAIL: a judge that exits $rc gets this run's row:"
    echo "$out" | sed 's/^/    /'
    cat "$dir/archive-row.json" 2>/dev/null | sed 's/^/    row: /'
    fail=1
  else
    echo "ok: a judge that exits $rc gets this run's row"
  fi
done

exit "$fail"
