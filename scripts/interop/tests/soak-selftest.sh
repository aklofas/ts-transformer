#!/usr/bin/env bash
# Self-test for soak.sh. Its teardown: a reused --outdir may hold an earlier
# run's soak-results.json and archive-row.json, and neither may pass for
# this run's. The lines run are soak.sh's own, from the judge's banner to
# the end of the archive row, under soak.sh's shell options; the judge and
# `report soak-row` are a stub binary. Its launch: what it refuses before
# it builds, run in a throwaway checkout with a stub cargo and binary, up
# to the preflight's exit.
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

# A throwaway checkout holding soak.sh and what it sources. cargo is a stub
# first on PATH (`metadata` names STUB_TARGET_DIR); the binary at the path
# soak.sh runs is a stub built "from" the checkout's HEAD that draws two
# profiles and passes the declaration's validation.
repo=$WORK/repo
mkdir -p "$repo/scripts/interop" "$repo/target/release" "$WORK/stubs"
cp "$SOAK" "$HERE/../lib.sh" "$repo/scripts/interop/"
cp -R "$HERE/../lib" "$repo/scripts/interop/"
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
git -C "$repo" init -q
git -C "$repo" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false \
  commit -q --allow-empty -m one
head=$(git -C "$repo" rev-parse HEAD)
cat >"$WORK/stubs/cargo" <<'STUB'
#!/usr/bin/env bash
echo "cargo $*" >>"$STUB_CALLS"
[[ "$1" != metadata ]] || printf '{"target_directory": "%s"}\n' "$STUB_TARGET_DIR"
exit 0
STUB
cat >"$repo/target/release/tst-interop" <<'STUB'
#!/usr/bin/env bash
echo "bin $*" >>"$STUB_CALLS"
case "$1" in
  build-commit) echo "$STUB_HEAD" ;;
  pick-profiles) printf 'audio\nav1-klv-b\n' ;;
  report) [[ "$*" == *--validate-only* ]] || exit 9 ;;
  *) exit 9 ;;
esac
STUB
chmod +x "$WORK/stubs/cargo" "$repo/target/release/tst-interop"

# launch <outdir> <soak.sh args...>: a preflight without the optional legs,
# its output in $out, its status in $rc, the stubs' calls in $WORK/calls.
launch() {
  local dir=$1
  shift
  : >"$WORK/calls"
  rc=0
  out=$(PATH="$WORK/stubs:$PATH" SRT_RECONNECT_MODE=background SOAK_MEM_BUDGET=1 SOAK_MEM_HEADROOM=1 \
    STUB_CALLS=$WORK/calls STUB_HEAD=$head STUB_TARGET_DIR=${STUB_TARGET_DIR:-$repo/target} \
    env -u CARGO_TARGET_DIR -u TSTRANS_NOT_A_RELEASE bash "$repo/scripts/interop/soak.sh" \
    --outdir "$dir" --preflight-only --no-rtsp-publish --no-rtsp-publish-es --no-whep "$@" 2>&1) || rc=$?
}

launch "$WORK/plain" --hours 48
if [[ $rc -ne 0 || "$out" != *"soak: preflight ok"* ]]; then
  echo "FAIL: the throwaway checkout's preflight must pass (rc=$rc):"
  echo "$out" | sed 's/^/    /'
  exit 1
fi

# The binary soak.sh runs is at a fixed path: a build that cargo sends
# elsewhere (CARGO_TARGET_DIR or build.target-dir) ends the launch before
# that binary runs.
if ! grep -q '^cargo metadata ' "$WORK/calls" || ! grep -q '^bin build-commit$' "$WORK/calls"; then
  echo "FAIL: a build into the checkout's target must pass the target check and reach the commit check:"
  sed 's/^/    call: /' "$WORK/calls"
  fail=1
else
  echo "ok: a build into the checkout's target passes the target check"
fi
mkdir -p "$WORK/elsewhere"
STUB_TARGET_DIR=$WORK/elsewhere launch "$WORK/redirected"
if [[ $rc -ne 2 || "$out" != *"soak.sh: cargo builds into $WORK/elsewhere, not $repo/target (CARGO_TARGET_DIR or build.target-dir is set)"* ]] ||
  grep -q '^bin ' "$WORK/calls"; then
  echo "FAIL: a redirected target directory must end the launch before the binary runs (rc=$rc):"
  echo "$out" | sed 's/^/    /'
  sed 's/^/    call: /' "$WORK/calls"
  fail=1
else
  echo "ok: a redirected target directory ends the launch before the binary runs"
fi

# The RSS-slope threshold is refused at launch unless it is a plain positive
# decimal: the judge would refuse it only at teardown, after the whole run.
for value in nan inf 0 0.0 -1 1e999 2e2 +200 .5 '200 '; do
  rm -rf "$WORK/threshold"
  launch "$WORK/threshold" --rss-slope-threshold-kb-per-hour "$value"
  if [[ $rc -ne 2 || -e "$WORK/threshold" || -s "$WORK/calls" ||
    "$out" != *"soak.sh: --rss-slope-threshold-kb-per-hour must be a positive decimal number, got: $value"* ]]; then
    echo "FAIL: the threshold '$value' must be refused before anything is written or built (rc=$rc):"
    echo "$out" | sed 's/^/    /'
    fail=1
  else
    echo "ok: the threshold '$value' is refused at launch"
  fi
done
# What is declared: a plain decimal as given; empty, as without the flag,
# the default for a run of 48 h.
for case in "150.5 150.5" "'' 200"; do
  read -r value want <<<"$case"
  [[ "$value" != "''" ]] || value=""
  rm -rf "$WORK/declared"
  launch "$WORK/declared" --hours 48 --rss-slope-threshold-kb-per-hour "$value"
  got=$(jq -r '.rss_slope_threshold_kb_per_hour' "$WORK/declared/soak-config.json" 2>/dev/null)
  if [[ $rc -ne 0 || "$got" != "$want" ]]; then
    echo "FAIL: the threshold '$value' must be declared as $want, got '$got' (rc=$rc):"
    echo "$out" | sed 's/^/    /'
    fail=1
  else
    echo "ok: the threshold '$value' is declared as $want"
  fi
done

# Each key of the declaration holds the value soak.sh ran with: the srt
# leg's outage (an outage other than the default, from the environment),
# the threshold, and each leg's reconnect mode (rist's sender is not
# managed, so it declares none).
export OUTAGE_PERIOD_S=7200 OUTAGE_DUR_S=45
rm -rf "$WORK/declaration"
launch "$WORK/declaration" --hours 48 --rss-slope-threshold-kb-per-hour 150.5
unset OUTAGE_PERIOD_S OUTAGE_DUR_S
if [[ $rc -ne 0 ]]; then
  echo "FAIL: the launch for the declaration must pass its preflight (rc=$rc):"
  echo "$out" | sed 's/^/    /'
  fail=1
fi
for check in '.legs.srt.outage.period_s 7200' '.legs.srt.outage.dur_s 45' \
  '.rss_slope_threshold_kb_per_hour 150.5' '.legs.srt.reconnect_mode "background"' \
  '.legs.rist.reconnect_mode null'; do
  read -r key want <<<"$check"
  got=$(jq -c "$key" "$WORK/declaration/soak-config.json" 2>/dev/null)
  if [[ "$got" != "$want" ]]; then
    echo "FAIL: soak-config.json's $key must be $want, got '$got'"
    fail=1
  else
    echo "ok: soak-config.json's $key is $want"
  fi
done

exit "$fail"
