#!/usr/bin/env bash
# Interop matrix: exchange the `tst-interop` driver's synthetic
# MPEG-TS/KLV traffic with real third-party tools (ffmpeg, TSDuck's
# `tsp`, GStreamer, VLC, mpv) over live SRT/RIST/UDP/TCP/HLS/RTSP
# sessions AND local per-profile analyzer/decode probes on this box,
# and write one evidence JSON file per cell, across two axes:
#   - transport axis: 36 cells, pinned to the "baseline" profile
#     (srt/udp/rist/tcp/hls/rtsp/rtsp-publish/rtsp-push/whep — the transport-axis
#     inventory).
#   - format axis: analyze/{ffprobe,tsanalyze,tsp-analyze}/<profile>,
#     decode/{ffplay,vlc,mpv,gst-play}/<profile>, and
#     srt-live/{us-to-ffmpeg,ffmpeg-to-us,us-to-tsp,tsp-to-us}/<profile>,
#     once per --profiles entry (the format-axis inventory).
#
# Validated on linux-x86_64; linux-aarch64 is expected to work for the
# orchestration itself but hasn't been validated yet, and separately
# depends on per-arch apt/deb availability of the peer tools below (see
# lib.sh's header for the full platform-support statement and the
# shell-portability stance this whole directory takes). Requires `jq`
# and `python3`
# (port allocation) on PATH; peer tools are individually optional —
# `have()` gates every cell that needs one, emitting
# SKIPPED_TOOL_MISSING instead of a fake pass/fail when it's absent.
#
# Usage:
#   run-matrix.sh --outdir DIR [--seconds N] [--cells GLOB] [--profiles LIST]
#                 [--only-subset NAME] [--allowed-skips LIST]
#                 [--au-sizes compact|realistic]
#
#   --outdir DIR      required. Cell JSON -> DIR/cells/*.json, per-cell
#                      combined (us + peer) logs -> DIR/logs/*.log,
#                      merged report -> DIR/results.json + results.md.
#   --seconds N        stream duration per cell, a positive integer
#                      (default 10). Every cell's process-kill budget
#                      scales off this (see lib.sh's cell_timeout).
#   --cells GLOB       bash-glob filter over cell ids (default "*", i.e.
#                      every cell). Cell ids look like
#                      "<transport>/<direction>-<peer>[-encrypted]" (36
#                      transport-axis cells, e.g. "srt/us-to-ffmpeg") or
#                      "<axis>/<peer>/<profile>" (format-axis cells, e.g.
#                      "decode/mpv/h266-klv") — pass 'srt/*' to run just
#                      the SRT block, 'decode/*' for every decode cell
#                      across every profile, etc. Quote it so the shell
#                      doesn't expand the glob itself.
#   --only-subset NAME run only the cells listed in expectations.toml's
#                      `[NAME_subset]` table (exact ids or trailing-`*`
#                      globs; --cells still narrows inside it). The
#                      interop workflow's linux-aarch64 job runs
#                      `--only-subset arm64`. The shape is "subset".
#   --profiles LIST    comma-separated profile names (default: all 12
#                      canonical profiles, lib.sh's $ALL_PROFILE_NAMES).
#                      Only the format axis scales with this list — the
#                      transport axis always runs against "baseline"
#                      regardless of what's listed (see the per-profile
#                      loop below for why: the 36-cell transport-axis
#                      inventory was designed and evidenced against "baseline"
#                      only; scaling it by profile too would multiply
#                      that count for no new signal the format axis
#                      doesn't already cover more precisely). Pass a
#                      short list (e.g. "baseline,h266-klv") for a
#                      faster local iteration loop.
#   --allowed-skips LIST  comma-separated list of cell ids this run
#                      tolerates as SKIPPED_TOOL_MISSING without failing
#                      the inventory check (default: none). Each entry
#                      is either an exact declared cell id or a pattern
#                      ending in a single trailing "*" (e.g.
#                      "decode/gst-play/*" to tolerate a box without
#                      gst-play-1.0 across every profile); entries may
#                      only use letters, digits, ".", "_", "/", "-" plus
#                      that one optional trailing "*" — no other shell
#                      or glob metacharacters ("?", "[...]", etc.) are
#                      accepted, so an "exact" entry can never
#                      accidentally match more than the one id it
#                      spells (malformed entries are a usage error, exit
#                      2). An exact entry that doesn't match a declared
#                      cell id is also a usage error (exit 2). The
#                      expanded, exact id list is what actually lands in
#                      inventory.json's `allowed_skips` — a local escape
#                      hatch for a box missing a peer tool. `interop.yml`
#                      never sets this (CI asserts the full census, not
#                      a tolerated subset of it).
#   --au-sizes MODE    video access-unit size regime, "compact" or
#                      "realistic" (default "realistic"). Passed to every
#                      `gen` and `send` this script runs, so the whole
#                      matrix exchanges GOP-structured AUs — keyframes
#                      tens of KB, inter frames single-digit KB, ~1.7 Mb/s
#                      at 30 fps — rather than the tens-of-bytes fixtures.
#                      That is the regime real peer tools are built for: a
#                      keyframe spanning hundreds of TS packets exercises
#                      PES packetization bursts, PCR catch-up insertion
#                      and reassembly that the compact AUs never reach.
#                      Pass "compact" to reproduce a pre-realism run.
#
# Before running anything, a declare pass calls every cell shape once
# per --profiles entry with DECLARE_ONLY=1 (each shape records the id
# it WOULD run and returns immediately) and writes the resulting exact
# {id, profile} multiset to DIR/inventory.json, whose `shape` field is
# "full" iff --cells is the default "*" AND --profiles is the
# default full 12-profile list AND no --only-subset, else "subset".
# `tst-interop report merge` is handed this file via --inventory and hard-fails (exit 2, no
# results.json written) if the cells actually produced don't exactly
# match the declared multiset (missing/duplicate/extra/undeclared skip).
#
# Exit code: `tst-interop report merge`'s (0 iff every FAIL matched an
# expectations.toml entry — see that file's header for the grammar).
#
# Cell naming / tier semantics: see README.md in this directory.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
# shellcheck source=lib.sh
source "$SCRIPT_DIR/lib.sh"

OUTDIR=""
SECONDS_ARG=10
CELLS_GLOB="*"
PROFILES_ARG="$ALL_PROFILE_NAMES"
ALLOWED_SKIPS_ARG=""
SUBSET_NAME=""
SUBSET_CELLS=""
# Realistic by default: the matrix's whole point is evidence against real
# peer tools, and a tools-facing run should exchange the AU sizes those
# tools are built for. See the --au-sizes note in the header.
AU_SIZES=realistic

# Every value-taking flag below reads $2. Under `set -u` a flag given as
# the last argument would otherwise abort with the shell's own bare
# "$2: unbound variable" at exit 1 — one guard in front of all of them
# keeps that an actionable usage error at exit 2, like every other
# argument mistake this script diagnoses.
require_value() {
  [[ $# -ge 2 ]] || {
    echo "run-matrix.sh: $1 requires a value" >&2
    exit 2
  }
  # A `--`-prefixed value is always a mistyped flag, never a real value:
  # no option this script takes accepts one (paths, a positive integer, a
  # glob, and comma lists of profile names / cell ids). Without this check
  # `--outdir --seconds 5` would set OUTDIR to the literal `--seconds` and
  # then fail on `5` — an error naming the wrong token.
  [[ $2 != --* ]] || {
    echo "run-matrix.sh: $1 requires a value, got the flag '$2'" >&2
    exit 2
  }
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --outdir)
      require_value "$@"
      OUTDIR=$2
      shift 2
      ;;
    --seconds)
      require_value "$@"
      SECONDS_ARG=$2
      shift 2
      ;;
    --cells)
      require_value "$@"
      CELLS_GLOB=$2
      shift 2
      ;;
    --profiles)
      require_value "$@"
      PROFILES_ARG=$2
      shift 2
      ;;
    --only-subset)
      require_value "$@"
      SUBSET_NAME=$2
      shift 2
      ;;
    --allowed-skips)
      require_value "$@"
      ALLOWED_SKIPS_ARG=$2
      shift 2
      ;;
    --au-sizes)
      require_value "$@"
      AU_SIZES=$2
      shift 2
      ;;
    -h | --help)
      awk 'NR > 1 && !/^#/ { exit } NR > 1' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "run-matrix.sh: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

[[ -n "$OUTDIR" ]] || {
  echo "run-matrix.sh: --outdir is required" >&2
  exit 2
}
[[ "$SECONDS_ARG" =~ ^[0-9]+$ && "$SECONDS_ARG" -gt 0 ]] || {
  echo "run-matrix.sh: --seconds must be a positive integer, got: $SECONDS_ARG" >&2
  exit 2
}
# Caught here rather than left to the driver: an unrecognized value would
# otherwise fail every `gen`/`send` in the run, one confusing cell at a
# time, minutes apart.
[[ "$AU_SIZES" == compact || "$AU_SIZES" == realistic ]] || {
  echo "run-matrix.sh: --au-sizes must be 'compact' or 'realistic', got: $AU_SIZES" >&2
  exit 2
}
if [[ -n "$SUBSET_NAME" ]]; then
  SUBSET_CELLS=$(subset_cells "$SCRIPT_DIR/expectations.toml" "$SUBSET_NAME") || {
    echo "run-matrix.sh: expectations.toml has no well-formed [${SUBSET_NAME}_subset] table" >&2
    exit 2
  }
  echo "run-matrix: --only-subset $SUBSET_NAME: $(tr '\n' ' ' <<<"$SUBSET_CELLS")" >&2
fi

# Hard dependencies, distinct from the optional per-cell peer tools
# `have()`/emit_skipped gate below: this script cannot run AT ALL
# without these (jq builds meta.json + every cell JSON; python3 backs
# free_port(); timeout wraps every process this script spawns). Fail
# loudly here with an actionable message rather than letting a missing
# one surface many minutes in as an obscure "command not found" from
# deep inside a cell shape — matters for the cloud-VM portability story
# (a fresh box may be missing one of these), not just this dev box/CI.
for dep in jq python3 timeout; do
  have "$dep" || {
    echo "run-matrix.sh: required tool '$dep' not found on PATH — install it before running this script (see README.md's header for the full prerequisite list)" >&2
    exit 2
  }
done

mkdir -p "$OUTDIR/cells" "$OUTDIR/logs" "$OUTDIR/work"
CELLS_DIR="$OUTDIR/cells"
LOGS_DIR="$OUTDIR/logs"
WORK="$OUTDIR/work"

# A reused --outdir may still hold *.json cell files from an earlier,
# differently-scoped run (e.g. a prior full run, or a prior --cells
# narrowing). Without clearing them, check_inventory would see a
# leftover file and treat it as "produced" for a cell this run never
# actually executed — "produced" must mean "written by THIS run", not
# "exists in this directory".
rm -f "$CELLS_DIR"/*.json

# Settle time between binding/starting the listening side of a cell and
# starting its peer — every scheme here binds/listens near-instantly
# once its process starts (confirmed for SRT/RIST/TCP/UDP/HLS/RTSP
# while developing this script), so a short fixed sleep is enough; no
# scheme needs the port to be independently probed as "ready".
SETTLE=2

# whep/* cells: how long `serve-whep` waits for the browser's session to
# connect before it starts pushing (a browser that joins late would miss
# the first keyframe and the records bound to it), and how long past the
# stream window the browser runs so its last samples land in the log.
# The browser's deadline counts from its launch, and headless Chrome on a
# runner has taken up to 6 s to reach the page script before the session
# even starts, so the margin must cover that start-up on top of the
# stream window: at 8 s two runs lost the window's last records.
WHEP_VIEWER_WAIT=15
WHEP_BROWSER_MARGIN=15

# warm_chrome <browser>
#
# Once per run, before the first whep/* cell: one throwaway headless launch
# on about:blank, capped at 20 s. A runner's first headless Chrome start
# has taken about 6 s against 0.2 s for the next one, enough to push the
# first cell's page past WHEP_VIEWER_WAIT; paid here, it stays outside
# every cell's measured window. serve-whep also starts its push the moment
# the viewer connects, so the wait is an upper bound, not a fixed delay.
CHROME_WARMED=""
warm_chrome() {
  [[ -z "$CHROME_WARMED" ]] || return 0
  CHROME_WARMED=1
  local t0 t1 dir="$WORK/warm-browser-profile"
  t0=$(date +%s%N)
  timeout --kill-after=5 20 "$1" --headless=new --no-sandbox --disable-gpu --no-first-run \
    --disable-background-networking --user-data-dir="$dir" --dump-dom about:blank \
    >/dev/null 2>&1 || true
  t1=$(date +%s%N)
  rm -rf "$dir"
  echo "run-matrix: warmed chrome in $(awk -v d="$((t1 - t0))" 'BEGIN { printf "%.1f", d / 1e9 }') s" >&2
}

# AES passphrase shared by every "encrypted" cell below. Length must
# clear SRT's 10-byte floor (RFC/libsrt: 10..79 chars); arbitrary
# otherwise — this is test-fixture traffic, not a real secret.
ENCRYPTION_PASSPHRASE="tst-interop-matrix-fixture-secret"

echo "run-matrix: building tst-interop (release)..." >&2
# Both *_FORCE_VENDORED vars matter, not just SRT's: rist-sys's build.rs
# registers `rerun-if-env-changed=RIST_FORCE_VENDORED`, so leaving it
# unset here (a) makes cargo re-run rist-sys's build script on every
# invocation of this file (its cached-build fingerprint never matches
# across runs that do vs. don't set it) and (b) on some future host
# where librist happens to be pkg-config-discoverable, would silently
# link the system copy instead of the vendored one this matrix's
# evidence is meant to be gathered against.
(cd "$REPO_ROOT" && SRT_FORCE_VENDORED=1 RIST_FORCE_VENDORED=1 cargo build --release -p tst-interop)
BIN="$REPO_ROOT/target/release/tst-interop"

jq -n \
  --arg host "$(hostname)" \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --arg seconds "$SECONDS_ARG" \
  --arg cells_glob "$CELLS_GLOB" \
  --arg au_sizes "$AU_SIZES" \
  --argjson tools "$(tool_versions_json)" \
  '{host: $host, date: $date, seconds_per_cell: ($seconds | tonumber),
    cells_glob: $cells_glob, au_sizes: $au_sizes, tools: $tools}' \
  >"$OUTDIR/meta.json"

# ---------------------------------------------------------------------
# Cell shapes
# ---------------------------------------------------------------------
# Every shape below writes ONE `$CELLS_DIR/<slug>.json` (via lib.sh's
# emit_* helpers) and ONE `$LOGS_DIR/<slug>.log` combining both sides'
# output. `direction` in the emitted cell always names OUR role
# (`send` = we push/serve, `recv` = we pull/listen) — matches
# crates/tst-interop/src/report/matrix.rs's own test fixtures.

# run_send_peer_recv <id> <peer> <tier> <our_url> <out_file> [--send-flag F]... [--video-floor-from-send] -- <peer_cmd...>
#
# We push (caller/connect) over <our_url>; the peer listens/receives
# and writes <out_file>. Verdict: our send must exit 0, <out_file> must
# be nonempty, and `verify --file <out_file>` must pass; a "transparent"
# tier additionally requires the sent-side stream_sha256 to equal
# <out_file>'s. Each --send-flag F adds one argument to our `send`
# command line (e.g. `--push` for an RTSP server that takes a publish).
# --video-floor-from-send adds a failure line of its own when the capture
# holds fewer video access units than the send pushed, minus one (a peer
# that writes until the stream ends may lose the last): kept apart from
# the verify line, an expectations row that excuses a known verify gap on
# that line cannot excuse a short capture too.
run_send_peer_recv() {
  local id=$1 peer=$2 tier=$3 our_url=$4 out_file=$5
  shift 5
  local -a send_extra=()
  local video_floor=""
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    case "$1" in
      --send-flag)
        send_extra+=("$2")
        shift 2
        ;;
      --video-floor-from-send)
        video_floor=1
        shift
        ;;
      *)
        echo "run_send_peer_recv: unknown option: $1" >&2
        exit 2
        ;;
    esac
  done
  [[ "${1:-}" == "--" ]] && shift
  local -a peer_cmd=("$@")

  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have "$peer"; then
    emit_skipped "$id" "$peer" send "$tier" "$peer not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local budget
  budget=$(cell_timeout "$SECONDS_ARG")

  {
    echo "=== cell: $id (tier=$tier, profile=$PROFILE) ==="
    echo "--- peer ($peer), listening/receiving -> $out_file ---"
    printf '+ '
    printf '%q ' "${peer_cmd[@]}"
    echo
  } >>"$log"

  timeout --kill-after=5 "${budget}s" "${peer_cmd[@]}" >>"$log" 2>&1 &
  local peer_pid=$!
  sleep "$SETTLE"

  local send_json="$WORK/$(slug "$id")-send.json"
  echo "--- us: send ($our_url${send_extra[*]:+ ${send_extra[*]}}) ---" >>"$log"
  local send_rc=0
  timeout --kill-after=3 "${budget}s" \
    "$BIN" send --profile "$PROFILE" --url "$our_url" --seconds "$SECONDS_ARG" --json "$send_json" \
    --au-sizes "$AU_SIZES" "${send_extra[@]}" \
    >>"$log" 2>&1 || send_rc=$?

  local peer_rc=0
  wait "$peer_pid" || peer_rc=$?
  echo "--- exit codes: send=$send_rc peer=$peer_rc ---" >>"$log"

  if [[ $send_rc -ne 0 ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "our send failed (exit $send_rc) — see log"
    return 0
  fi
  if [[ ! -s "$out_file" ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "peer produced no (or empty) output file (peer exit $peer_rc)"
    return 0
  fi

  local vjson="$WORK/$(slug "$id")-verify.json"
  local vrc=0
  timeout --kill-after=5 "${budget}s" \
    "$BIN" verify --file "$out_file" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$vjson" \
    >>"$log" 2>&1 || vrc=$?

  # Every jq read below is guarded against a truncated/malformed
  # tool-produced JSON file — see run_peer_send_recv's matching comment
  # for why a bare `x=$(jq ...)` would otherwise abort the whole matrix.
  local -a reasons=()
  if [[ $vrc -ne 0 ]]; then
    local verify_failures
    verify_failures=$(jq -r '.failures | join("; ")' "$vjson" 2>/dev/null) || verify_failures="(unparseable failures list)"
    reasons+=("verify FAILed against the peer's captured file: $verify_failures")
  fi
  if [[ "$tier" == "transparent" ]]; then
    local sent_hash got_hash
    sent_hash=$(jq -r '.stream_sha256' "$send_json" 2>/dev/null) || sent_hash=""
    got_hash=$(jq -r '.metrics.stream_sha256' "$vjson" 2>/dev/null) || got_hash=""
    if [[ -z "$sent_hash" || -z "$got_hash" || "$sent_hash" != "$got_hash" ]]; then
      reasons+=("byte-transparent tier: stream_sha256 mismatch (sent ${sent_hash:-<unparseable>}, peer capture ${got_hash:-<unparseable>})")
    fi
  fi
  if [[ -n "$video_floor" ]]; then
    local sent_aus got_aus
    sent_aus=$(jq -r '.video_aus // empty' "$send_json" 2>/dev/null) || sent_aus=""
    got_aus=$(jq -r '.metrics.video_aus // empty' "$vjson" 2>/dev/null) || got_aus=""
    echo "--- video AUs: sent ${sent_aus:-<unparseable>}, in the capture ${got_aus:-<unparseable>} ---" >>"$log"
    if [[ ! "$sent_aus" =~ ^[0-9]+$ || ! "$got_aus" =~ ^[0-9]+$ ]] || ((sent_aus == 0)) || ((got_aus < sent_aus - 1)); then
      reasons+=("short capture: ${got_aus:-<unparseable>} video AUs, want >= $((${sent_aus:-1} - 1)) and at least one (the send pushed ${sent_aus:-<unparseable>}; only the last may be missing)")
    fi
  fi

  local mjson="$WORK/$(slug "$id")-metrics.json"
  metrics_only "$vjson" "$mjson"
  if [[ ${#reasons[@]} -eq 0 ]]; then
    emit_pass "$id" "$peer" send "$tier" "$log" "$mjson"
  else
    emit_fail "$id" "$peer" send "$tier" "$log" "$mjson" "${reasons[@]}"
  fi
}

# redact_creds — stdin to stdout with the password of any URL's user:password@
# replaced, so a cell's log never holds a credential (the Rust side prints
# its URLs through redact_url).
redact_creds() {
  sed -E 's#(://[^/:@ ]+):[^/@ ]*@#\1:<redacted>@#g'
}

# run_peer_send_recv <id> <peer> <tier> <our_url> [--remuxed] [--expect P] [--klv-digest-of FILE] -- <peer_cmd...>
#
# The peer pushes (from $GEN_FILE, already baked into peer_cmd by the
# caller); we listen/receive over <our_url>. Verdict: our recv must
# produce a JSON report and PASS its own profile-invariant check; a
# "transparent" tier additionally requires our received stream_sha256
# to equal $GEN_FILE's own (pre-computed in $GEN_STREAM_SHA).
#
# --remuxed passes `recv --remuxed`: the capture crossed a re-muxer that
# keeps the content but picks its own PIDs, so recv skips the
# generator-layout oracles and lists them in its report's
# `skipped_oracles` (the cell's log records the flag on the recv line).
# --expect P judges the capture against profile P instead of $PROFILE,
# for a cell whose peer pushes a file of another profile; the cell is
# still recorded under $PROFILE, the axis it belongs to. Either flag is a
# relaxation, so the cell record declares it: its metrics gain the recv
# report's `profile` (as `judged_profile`) and `skipped_oracles`, and
# `report render` prints both on the row.
# --klv-digest-of FILE gates KLV content: the cell computes FILE's KLV
# set digest with `verify` and fails with "KLV set digest mismatch"
# unless the recv report's `metrics.klv_set_sha256` equals it. For a
# remux cell, whose recv verdict holds KLV only to a count floor.
# --klv-placement N passes `recv --klv-placement N`: every KLV record is
# held to the video access unit it was generated with (N generations).
run_peer_send_recv() {
  local id=$1 peer=$2 tier=$3 our_url=$4
  shift 4
  local expect_profile=$PROFILE klv_src=""
  local -a recv_extra=()
  while [[ $# -gt 0 && "$1" != "--" ]]; do
    case "$1" in
      --remuxed)
        recv_extra+=(--remuxed)
        shift
        ;;
      --expect)
        expect_profile=$2
        shift 2
        ;;
      --klv-digest-of)
        klv_src=$2
        shift 2
        ;;
      --klv-placement)
        recv_extra+=(--klv-placement "$2")
        shift 2
        ;;
      *)
        echo "run_peer_send_recv: unknown option: $1" >&2
        exit 2
        ;;
    esac
  done
  [[ "${1:-}" == "--" ]] && shift
  local -a peer_cmd=("$@")

  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have "$peer"; then
    emit_skipped "$id" "$peer" recv "$tier" "$peer not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local budget
  budget=$(cell_timeout "$SECONDS_ARG")

  echo "=== cell: $id (tier=$tier, profile=$PROFILE) ===" >>"$log"
  echo "--- us: recv (listening on $our_url, expect $expect_profile${recv_extra[*]:+, ${recv_extra[*]}}) ---" | redact_creds >>"$log"

  local recv_json="$WORK/$(slug "$id")-recv.json"
  # --strict only for the transparent (byte-identical) tier: a lossy/
  # remux tier is allowed to carry Discontinuity events (impairment,
  # re-encode boundaries), but a transparent cell must be lossless end
  # to end, so a Discontinuity there is itself a failure worth catching
  # (NonConformant always fails, in either mode — see verify::VerifyMode).
  local -a strict=()
  [[ "$tier" == "transparent" ]] && strict=(--strict)
  timeout --kill-after=5 "${budget}s" \
    "$BIN" recv --url "$our_url" --expect "$expect_profile" --seconds "$SECONDS_ARG" --json "$recv_json" \
    "${strict[@]}" "${recv_extra[@]}" \
    >>"$log" 2>&1 &
  local recv_pid=$!
  sleep "$SETTLE"

  {
    echo "--- peer ($peer), sending from $GEN_FILE ---"
    printf '+ '
    printf '%q ' "${peer_cmd[@]}"
    echo
  } | redact_creds >>"$log"
  local peer_rc=0
  local peer_log="$WORK/$(slug "$id")-peer.log"
  timeout --kill-after=5 "${budget}s" "${peer_cmd[@]}" >"$peer_log" 2>&1 || peer_rc=$?
  redact_creds <"$peer_log" >>"$log"
  rm -f "$peer_log"

  local recv_rc=0
  wait "$recv_pid" || recv_rc=$?
  echo "--- exit codes: peer=$peer_rc recv=$recv_rc ---" >>"$log"

  if [[ ! -s "$recv_json" ]]; then
    emit_fail "$id" "$peer" recv "$tier" "$log" - \
      "our recv produced no JSON output (recv exit $recv_rc, peer exit $peer_rc)"
    return 0
  fi

  # jq reads a file the peer/our own process can leave truncated (e.g. a
  # `timeout --kill-after` mid-write) — a bare `x=$(jq ...)` propagates
  # jq's failure as the assignment's own exit status and aborts the WHOLE
  # matrix under `set -e`. Every jq call below is guarded the same way:
  # `|| var=""`, then `-z` is treated as its own explicit failure reason
  # rather than silently falling through (an empty `pass` must never be
  # mistaken for `pass != "true"`'s ordinary FAIL path, and two empty
  # hashes must never compare as a false "match").
  local pass
  pass=$(jq -r '.pass' "$recv_json" 2>/dev/null) || pass=""
  local -a reasons=()
  if [[ -z "$pass" ]]; then
    reasons+=("our recv wrote unparseable JSON (possibly truncated by a kill-after) — see $recv_json")
  elif [[ "$pass" != "true" ]]; then
    local recv_failures
    recv_failures=$(jq -r '.failures | join("; ")' "$recv_json" 2>/dev/null) || recv_failures="(unparseable failures list)"
    reasons+=("recv FAILed: $recv_failures")
  fi
  if [[ "$tier" == "transparent" ]]; then
    local got_hash
    got_hash=$(jq -r '.metrics.stream_sha256' "$recv_json" 2>/dev/null) || got_hash=""
    if [[ -z "$got_hash" || "$got_hash" != "$GEN_STREAM_SHA" ]]; then
      reasons+=("byte-transparent tier: stream_sha256 mismatch (source $GEN_STREAM_SHA, received ${got_hash:-<unparseable>})")
    fi
  fi
  if [[ -n "$klv_src" ]]; then
    # The source's digest comes from the same Tally the receiver ran, so
    # the two are the same order-insensitive hash over the same record
    # bytes. `verify`'s own pass/fail is not the point here (only its
    # digest is), so its exit status is logged, not judged.
    local src_vjson="$WORK/$(slug "$id")-klv-src-verify.json" src_klv got_klv src_rc=0
    "$BIN" verify --file "$klv_src" --expect "$expect_profile" --seconds "$SECONDS_ARG" \
      --json "$src_vjson" >>"$log" 2>&1 || src_rc=$?
    src_klv=$(jq -r '.metrics.klv_set_sha256 // ""' "$src_vjson" 2>/dev/null) || src_klv=""
    got_klv=$(jq -r '.metrics.klv_set_sha256 // ""' "$recv_json" 2>/dev/null) || got_klv=""
    echo "--- KLV set digest: source ${src_klv:-<none>} (verify exit $src_rc), received ${got_klv:-<none>} ---" >>"$log"
    if [[ -z "$src_klv" || -z "$got_klv" || "$src_klv" != "$got_klv" ]]; then
      # Name where the loss happened: re-muxer, app channel or sender.
      local pm_dropped pm_align pm_steps pm_app pm_rtp
      pm_dropped=$(jq -r '.publish_mount.klv_units_dropped // "?"' "$recv_json" 2>/dev/null) || pm_dropped="?"
      pm_align=$(jq -r '.publish_mount.alignment // "?"' "$recv_json" 2>/dev/null) || pm_align="?"
      pm_steps=$(jq -r '.publish_mount.alignment_steps // "?"' "$recv_json" 2>/dev/null) || pm_steps="?"
      pm_app=$(jq -r '.publish_mount.frames_dropped_app // "?"' "$recv_json" 2>/dev/null) || pm_app="?"
      pm_rtp=$(jq -r '.publish_mount.rtp_packets_received // "?"' "$recv_json" 2>/dev/null) || pm_rtp="?"
      reasons+=("KLV set digest mismatch (source ${src_klv:-<unparseable>}, received ${got_klv:-<unparseable>}; re-muxer dropped ${pm_dropped} KLV units, alignment=${pm_align} steps=${pm_steps}, app channel dropped ${pm_app} frames, ${pm_rtp} RTP packets received)")
    fi
  fi

  local mjson="$WORK/$(slug "$id")-metrics.json"
  metrics_only "$recv_json" "$mjson"
  # Carry the publish mount's own counters on the cell record: the recv
  # report under $WORK is not uploaded, and a KLV digest mismatch is
  # unattributable without klv_units_dropped / frames_dropped_app /
  # rtp_packets_received (one record was once lost on CI with the cause unknown).
  if [[ -s "$mjson" ]] && jq -e '.publish_mount != null' "$recv_json" >/dev/null 2>&1; then
    jq --slurpfile r "$recv_json" '. + {publish_mount: $r[0].publish_mount}' \
      "$mjson" >"$mjson.tmp" 2>/dev/null && mv "$mjson.tmp" "$mjson" || rm -f "$mjson.tmp"
  fi
  if [[ ${#recv_extra[@]} -gt 0 || "$expect_profile" != "$PROFILE" ]] && [[ -s "$mjson" ]]; then
    # Declare the relaxation on the cell record itself: the recv report
    # under $WORK is not part of the uploaded results.
    jq --slurpfile r "$recv_json" \
      '. + {judged_profile: $r[0].profile, skipped_oracles: $r[0].skipped_oracles}' \
      "$mjson" >"$mjson.tmp" 2>/dev/null && mv "$mjson.tmp" "$mjson" || rm -f "$mjson.tmp"
  fi
  if [[ ${#reasons[@]} -eq 0 ]]; then
    emit_pass "$id" "$peer" recv "$tier" "$log" "$mjson"
  else
    emit_fail "$id" "$peer" recv "$tier" "$log" "$mjson" "${reasons[@]}"
  fi
}

# run_serve_peer_pull <id> <peer> <tier> <our_serve_url> <out_file> -- <peer_cmd...>
#
# We BIND (HLS HTTP server / RTSP server) and serve $SECONDS_ARG of
# traffic, wall-clock paced, then keep serving for the driver's own
# LINGER (10s — crates/tst-interop/src/serve.rs); the peer pulls and
# writes <out_file>. Same file-based verdict shape as
# run_send_peer_recv, just no sent-side CellMetrics (serve mode's
# `send` doesn't accept --json — see serve.rs's doc comment) and a
# longer timeout budget for our own side.
run_serve_peer_pull() {
  local id=$1 peer=$2 tier=$3 our_serve_url=$4 out_file=$5
  shift 5
  [[ "${1:-}" == "--" ]] && shift
  local -a peer_cmd=("$@")

  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have "$peer"; then
    emit_skipped "$id" "$peer" send "$tier" "$peer not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local sbudget pbudget
  sbudget=$(serve_timeout "$SECONDS_ARG")
  pbudget=$(cell_timeout "$SECONDS_ARG")

  echo "=== cell: $id (tier=$tier, profile=$PROFILE) ===" >>"$log"
  echo "--- us: serve ($our_serve_url) ---" | redact_creds >>"$log"

  timeout --kill-after=5 "${sbudget}s" \
    "$BIN" send --profile "$PROFILE" --url "$our_serve_url" --seconds "$SECONDS_ARG" \
    --au-sizes "$AU_SIZES" \
    >>"$log" 2>&1 &
  local serve_pid=$!
  sleep 2 # bind + mux/HTTP-server setup

  {
    echo "--- peer ($peer), pulling -> $out_file ---"
    printf '+ '
    printf '%q ' "${peer_cmd[@]}"
    echo
  } | redact_creds >>"$log"
  local peer_rc=0
  local peer_log="$WORK/$(slug "$id")-peer.log"
  timeout --kill-after=5 "${pbudget}s" "${peer_cmd[@]}" >"$peer_log" 2>&1 || peer_rc=$?
  redact_creds <"$peer_log" >>"$log"
  rm -f "$peer_log"

  local serve_rc=0
  wait "$serve_pid" || serve_rc=$?
  echo "--- exit codes: peer=$peer_rc serve=$serve_rc ---" >>"$log"

  if [[ ! -s "$out_file" ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - \
      "peer produced no (or empty) output file (peer exit $peer_rc, serve exit $serve_rc)"
    return 0
  fi

  local vjson="$WORK/$(slug "$id")-verify.json"
  local vrc=0
  timeout --kill-after=5 "${pbudget}s" \
    "$BIN" verify --file "$out_file" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$vjson" \
    >>"$log" 2>&1 || vrc=$?

  local mjson="$WORK/$(slug "$id")-metrics.json"
  metrics_only "$vjson" "$mjson"
  if [[ $vrc -eq 0 ]]; then
    emit_pass "$id" "$peer" send "$tier" "$log" "$mjson"
  else
    # Guarded (see run_send_peer_recv's comment) — $vjson can be
    # truncated/malformed if `verify` itself was the process killed by
    # `timeout --kill-after` above.
    local verify_failures
    verify_failures=$(jq -r '.failures | join("; ")' "$vjson" 2>/dev/null) || verify_failures="(unparseable failures list)"
    emit_fail "$id" "$peer" send "$tier" "$log" "$mjson" \
      "verify FAILed against the peer's captured file: $verify_failures"
  fi
}

# run_serve_peer_probe <id> <peer> <our_serve_url> -- <peer_cmd...>
#
# Same serve setup as run_serve_peer_pull, but the peer is a
# decode-only probe (no capture file to verify) — mirrors this
# project's own pre-release decoder-compatibility spot check: PASS iff
# the peer's combined output has no error/fatal/cannot/failed marker.
# Tier is always "n/a" (there is nothing byte- or structure-level to
# compare — a clean decode is the only signal).
run_serve_peer_probe() {
  local id=$1 peer=$2 our_serve_url=$3
  shift 3
  [[ "${1:-}" == "--" ]] && shift
  local -a peer_cmd=("$@")

  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have "$peer"; then
    emit_skipped "$id" "$peer" send n/a "$peer not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local sbudget pbudget
  sbudget=$(serve_timeout "$SECONDS_ARG")
  pbudget=$(cell_timeout "$SECONDS_ARG")

  echo "=== cell: $id (decode-probe, no file-verify, profile=$PROFILE) ===" >>"$log"
  echo "--- us: serve ($our_serve_url) ---" >>"$log"

  timeout --kill-after=5 "${sbudget}s" \
    "$BIN" send --profile "$PROFILE" --url "$our_serve_url" --seconds "$SECONDS_ARG" \
    --au-sizes "$AU_SIZES" \
    >>"$log" 2>&1 &
  local serve_pid=$!
  sleep 2

  local probe_log="$WORK/$(slug "$id")-probe.log"
  {
    echo "--- peer ($peer), decode-probe ---"
    printf '+ '
    printf '%q ' "${peer_cmd[@]}"
    echo
  } >>"$log"
  local peer_rc=0
  timeout --kill-after=5 "${pbudget}s" "${peer_cmd[@]}" >"$probe_log" 2>&1 || peer_rc=$?
  cat "$probe_log" >>"$log"

  local serve_rc=0
  wait "$serve_pid" || serve_rc=$?
  echo "--- exit codes: probe=$peer_rc serve=$serve_rc ---" >>"$log"

  # Same permissive, case-insensitive, whole-word marker grep this
  # project's own decoder-compatibility checks use — but first
  # strip VLC's known-harmless sandbox-startup noise (no PulseAudio/
  # D-Bus session/$DISPLAY in this headless box: VLC's default
  # `--extraintf` list tries `dbus`+`globalhotkeys` regardless of
  # `--intf dummy`, logs an "error"-labeled line when each fails to
  # init, then falls back to the dummy interface successfully — none of
  # that reflects on whether the RTSP stream itself decoded cleanly).
  # A real stream/decode problem (e.g. VLC's own "buffer deadlock
  # prevented") is untouched by this filter.
  local filtered
  filtered=$(grep -Ev "$VLC_ENV_NOISE" "$probe_log" || true)
  if grep -Eqi '\b(error|fatal|cannot|failed)\b' <<<"$filtered"; then
    # sed reads to the end, here and below: under set -e and pipefail a reader
    # that leaves early (head) ends the whole run instead of this cell.
    local sample
    sample=$(grep -Ei '\b(error|fatal|cannot|failed)\b' <<<"$filtered" | sed -n 1,3p | tr '\n' ';')
    emit_fail "$id" "$peer" send n/a "$log" - "decoder reported error/fatal markers: $sample"
  else
    emit_pass "$id" "$peer" send n/a "$log" -
  fi
}

# ---------------------------------------------------------------------
# Format-axis cell shapes (local analyzer/decode probes, no transport)
# ---------------------------------------------------------------------
# All three run against $GEN_FILE (the already-generated per-profile
# source, set by the per-profile loop at the bottom of this script) —
# there is no us-side send/recv/serve role at all, so `direction` and
# `tier` are both "n/a" on every cell these shapes emit (mirrors
# rtsp-serve/vlc-probe's existing decode-only convention).

# run_analyze_ffprobe <profile>
#
# Structural probe: `ffprobe -show_streams -of json` on $GEN_FILE,
# asserting the expected total stream count (see lib.sh's
# expected_stream_count doc comment for the formula and its one known,
# deliberate gap: AV1 profiles pass this count-only check even though
# ffmpeg misclassifies the AV1 PID as `codec_type: data`).
run_analyze_ffprobe() {
  local profile=$1
  local id="analyze/ffprobe/$profile"
  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  echo "run-matrix: cell $id" >&2
  if ! have ffprobe; then
    emit_skipped "$id" ffprobe n/a n/a "ffprobe not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local budget
  budget=$(cell_timeout "$SECONDS_ARG")
  local json="$WORK/$(slug "$id").json"
  local rc=0
  timeout --kill-after=5 "${budget}s" ffprobe -v quiet -show_streams -of json "$GEN_FILE" \
    >"$json" 2>"$log" || rc=$?

  local want got
  want=$(expected_stream_count "$profile")
  got=$(jq '.streams | length' "$json" 2>/dev/null) || got=""
  {
    echo "=== cell: $id (analyze-probe, no transport, profile=$profile) ==="
    echo "ffprobe exit=$rc want_streams=$want got_streams=${got:-<unparseable>}"
  } >>"$log"

  if [[ $rc -ne 0 ]]; then
    emit_fail "$id" ffprobe n/a n/a "$log" - "ffprobe exited $rc — see log"
  elif [[ -z "$got" ]]; then
    emit_fail "$id" ffprobe n/a n/a "$log" - "ffprobe produced unparseable JSON — see $json"
  elif [[ "$got" != "$want" ]]; then
    emit_fail "$id" ffprobe n/a n/a "$log" - "stream count mismatch: got $got, want $want"
  else
    emit_pass "$id" ffprobe n/a n/a "$log" -
  fi
}

# run_analyze_counter_probe <tool> <id-suffix> <verdict-fn> -- <cmd...>
#
# Shared body for the counter-based analyze/* cells (tsanalyze --normalized,
# tsp -P analyze): run <cmd...> under the per-cell timeout, capture combined
# stdout+stderr, then call <verdict-fn> with the captured text. <verdict-fn>
# must echo "0" for a clean run or a human-readable non-"0" reason otherwise
# — see lib.sh's tsanalyze_ts_line_counters_zero / tsp_analyze_counters_zero
# doc comments for the two verdict fns this currently drives (the latter
# explains why these cells can't reuse the generic error-marker grep: the
# report's own field LABELS contain the bare word "error").
run_analyze_counter_probe() {
  local tool=$1 id_suffix=$2 verdict_fn=$3
  shift 3
  [[ "${1:-}" == "--" ]] && shift
  local -a cmd=("$@")
  local id="analyze/$id_suffix"
  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  echo "run-matrix: cell $id" >&2
  if ! have "$tool"; then
    emit_skipped "$id" "$tool" n/a n/a "$tool not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local budget
  budget=$(cell_timeout "$SECONDS_ARG")
  local rc=0 out
  out=$(timeout --kill-after=5 "${budget}s" "${cmd[@]}" 2>&1) || rc=$?
  {
    echo "=== cell: $id (analyze-probe, no transport) ==="
    echo "$out"
  } >>"$log"

  local verdict
  verdict=$("$verdict_fn" "$out") || verdict="$verdict_fn itself failed — see log"
  if [[ $rc -ne 0 ]]; then
    emit_fail "$id" "$tool" n/a n/a "$log" - "$tool exited $rc — see log"
  elif [[ "$verdict" == "0" ]]; then
    emit_pass "$id" "$tool" n/a n/a "$log" -
  else
    emit_fail "$id" "$tool" n/a n/a "$log" - "$verdict"
  fi
}

# run_decode_probe <player> <profile> -- <player_cmd...>
#
# Local, no-transport container-acceptance probe (see lib.sh's
# DECODE_PAYLOAD_NOISE doc comment for the pass criterion and the
# verified, per-player exclusion filters). Exit code of <player_cmd> is
# IGNORED on purpose — mirrors this project's own pre-release
# decoder-compatibility check's `|| true` convention verbatim; decode
# acceptance here is signaled purely through log content, exactly as
# established there.
run_decode_probe() {
  local player=$1 profile=$2
  shift 2
  [[ "${1:-}" == "--" ]] && shift
  local -a player_cmd=("$@")
  local id="decode/$player/$profile"

  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  echo "run-matrix: cell $id" >&2
  # gst-play's real binary is gst-play-1.0 (matches the invocation this
  # project's own pre-release decoder-compatibility check uses); the
  # cell id keeps the short "gst-play" form per the task's Interfaces
  # line, mirroring how "srt/us-to-gst" already abbreviates its
  # gst-launch-1.0 peer.
  local bin_name=$player
  [[ "$player" == "gst-play" ]] && bin_name="gst-play-1.0"
  if ! have "$bin_name"; then
    emit_skipped "$id" "$bin_name" n/a n/a "$bin_name not installed on this box"
    return 0
  fi

  local log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  local budget
  budget=$(cell_timeout "$SECONDS_ARG")
  {
    echo "=== cell: $id (decode-probe, no transport, profile=$profile) ==="
    echo "--- pre-release decoder-compatibility invocation, lifted verbatim (exit code ignored, see this function's doc comment) ---"
    printf '+ '
    printf '%q ' "${player_cmd[@]}"
    echo
  } >>"$log"
  # Player output goes to its OWN file, separate from $log's header/
  # command-echo lines above — some invocations' own ARGUMENTS contain
  # marker words (e.g. ffplay's "-loglevel error"), so grepping the
  # combined $log (command line included) would false-positive on our
  # own echoed command rather than the player's actual output. $probe_log
  # is appended into $log afterward purely for human-readable context
  # (mirrors run_serve_peer_probe's identical split).
  local probe_log="$WORK/$(slug "$id")-probe.log"
  timeout --kill-after=5 "${budget}s" "${player_cmd[@]}" >"$probe_log" 2>&1 || true
  cat "$probe_log" >>"$log"

  # Every grep -v below is guarded with `|| true` — a fully-clean probe
  # log legitimately filters down to ZERO remaining lines, which is
  # `grep -v`'s normal "no lines passed the filter" exit status 1, not
  # an error; a bare (unguarded) assignment here would abort the whole
  # matrix under `set -e` on the very first fully-clean cell (see
  # run_send_peer_recv's comment for the general `set -e` +
  # `local x; x=$(...)` gotcha this mirrors).
  local filtered
  filtered=$(grep -Ev "$DECODE_PAYLOAD_NOISE" "$probe_log" || true)
  case "$player" in
    ffplay) filtered=$(grep -Ev "$FFPLAY_ENV_NOISE" <<<"$filtered" || true) ;;
    vlc) filtered=$(grep -Ev "$VLC_ENV_NOISE" <<<"$filtered" || true) ;;
    gst-play) filtered=$(grep -Ev "$GST_PLAY_ENV_NOISE" <<<"$filtered" || true) ;;
  esac

  local -a reasons=()
  if grep -Eqi '\b(error|fatal|cannot|failed)\b' <<<"$filtered"; then
    local sample
    sample=$(grep -Ei '\b(error|fatal|cannot|failed)\b' <<<"$filtered" | sed -n 1,3p | tr '\n' ';')
    reasons+=("decoder reported error/fatal markers: $sample")
  fi
  if [[ "$player" == "mpv" ]] && grep -q "$MPV_NO_STREAMS_SELECTED" "$probe_log"; then
    reasons+=("mpv selected no stream at all (see lib.sh's MPV_NO_STREAMS_SELECTED doc comment for the verified --no-video/no-audio-track mechanism)")
  fi

  if [[ ${#reasons[@]} -eq 0 ]]; then
    emit_pass "$id" "$bin_name" n/a n/a "$log" -
  else
    emit_fail "$id" "$bin_name" n/a n/a "$log" - "${reasons[@]}"
  fi
}

# ---------------------------------------------------------------------
# Per-transport cell definitions
# ---------------------------------------------------------------------
# Every function below assumes $GEN_FILE / $GEN_STREAM_SHA are set
# (the per-profile loop at the bottom of this script does that before
# calling any of them) and reads $PROFILE / $SECONDS_ARG / $BIN.

srt_cells() {
  local port

  port=$(free_port)
  run_send_peer_recv "srt/us-to-ffmpeg" ffmpeg remux \
    "srt://127.0.0.1:$port?mode=caller" "$WORK/srt_us-to-ffmpeg.ts" -- \
    ffmpeg -y -loglevel warning -i "srt://127.0.0.1:$port?mode=listener" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/srt_us-to-ffmpeg.ts"

  port=$(free_port)
  run_peer_send_recv "srt/ffmpeg-to-us" ffmpeg remux \
    "srt://:$port?mode=listener" -- \
    ffmpeg -y -re -loglevel warning -i "$GEN_FILE" -c copy -copy_unknown -f mpegts \
    "srt://127.0.0.1:$port?mode=caller"

  port=$(free_port)
  run_send_peer_recv "srt/us-to-tsp" tsp transparent \
    "srt://127.0.0.1:$port?mode=caller" "$WORK/srt_us-to-tsp.ts" -- \
    tsp -I srt --listener ":$port" -O file "$WORK/srt_us-to-tsp.ts"

  port=$(free_port)
  run_peer_send_recv "srt/tsp-to-us" tsp transparent \
    "srt://:$port?mode=listener" -- \
    tsp -I file "$GEN_FILE" -P regulate -O srt --caller "127.0.0.1:$port" --linger 5

  port=$(free_port)
  run_send_peer_recv "srt/us-to-gst" gst-launch-1.0 transparent \
    "srt://127.0.0.1:$port?mode=caller" "$WORK/srt_us-to-gst.ts" -- \
    gst-launch-1.0 srtsrc "uri=srt://0.0.0.0:$port?mode=listener" ! \
    filesink "location=$WORK/srt_us-to-gst.ts"

  port=$(free_port)
  run_peer_send_recv "srt/gst-to-us" gst-launch-1.0 transparent \
    "srt://:$port?mode=listener" -- \
    gst-launch-1.0 filesrc "location=$GEN_FILE" ! \
    tsparse set-timestamps=true smoothing-latency=100000 ! \
    srtsink "uri=srt://127.0.0.1:$port?mode=caller"

  # Encrypted cells cover the ffmpeg and tsp pairs only; there is no
  # gst srtsrc/srtsink encrypted cell.
  port=$(free_port)
  run_send_peer_recv "srt/us-to-ffmpeg-encrypted" ffmpeg remux \
    "srt://127.0.0.1:$port?mode=caller&passphrase=$ENCRYPTION_PASSPHRASE" \
    "$WORK/srt_us-to-ffmpeg-encrypted.ts" -- \
    ffmpeg -y -loglevel warning -passphrase "$ENCRYPTION_PASSPHRASE" \
    -i "srt://127.0.0.1:$port?mode=listener" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/srt_us-to-ffmpeg-encrypted.ts"

  # -passphrase is an SRT-protocol AVOption: it must sit between -i and
  # the OUTPUT url here (the encrypted side is the SRT *output*, not
  # the plain-file input) — ffmpeg applies an option to whichever -i/
  # output it immediately precedes, and rejects it as "not found" on
  # the wrong side (confirmed empirically while developing this script).
  port=$(free_port)
  run_peer_send_recv "srt/ffmpeg-to-us-encrypted" ffmpeg remux \
    "srt://:$port?mode=listener&passphrase=$ENCRYPTION_PASSPHRASE" -- \
    ffmpeg -y -re -loglevel warning \
    -i "$GEN_FILE" -c copy -copy_unknown -passphrase "$ENCRYPTION_PASSPHRASE" -f mpegts \
    "srt://127.0.0.1:$port?mode=caller"

  port=$(free_port)
  run_send_peer_recv "srt/us-to-tsp-encrypted" tsp transparent \
    "srt://127.0.0.1:$port?mode=caller&passphrase=$ENCRYPTION_PASSPHRASE" \
    "$WORK/srt_us-to-tsp-encrypted.ts" -- \
    tsp -I srt --listener ":$port" --passphrase "$ENCRYPTION_PASSPHRASE" \
    -O file "$WORK/srt_us-to-tsp-encrypted.ts"

  port=$(free_port)
  run_peer_send_recv "srt/tsp-to-us-encrypted" tsp transparent \
    "srt://:$port?mode=listener&passphrase=$ENCRYPTION_PASSPHRASE" -- \
    tsp -I file "$GEN_FILE" -P regulate -O srt --caller "127.0.0.1:$port" \
    --linger 5 --passphrase "$ENCRYPTION_PASSPHRASE"
}

udp_cells() {
  local port

  port=$(free_port)
  run_send_peer_recv "udp/us-to-ffmpeg" ffmpeg remux \
    "udp://127.0.0.1:$port" "$WORK/udp_us-to-ffmpeg.ts" -- \
    ffmpeg -y -loglevel warning -i "udp://127.0.0.1:$port" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/udp_us-to-ffmpeg.ts"

  port=$(free_port)
  run_peer_send_recv "udp/ffmpeg-to-us" ffmpeg remux \
    "udp://127.0.0.1:$port" -- \
    ffmpeg -y -re -loglevel warning -i "$GEN_FILE" -c copy -copy_unknown -f mpegts \
    "udp://127.0.0.1:$port"

  port=$(free_port)
  run_send_peer_recv "udp/us-to-tsp" tsp transparent \
    "udp://127.0.0.1:$port" "$WORK/udp_us-to-tsp.ts" -- \
    tsp -I ip "$port" -O file "$WORK/udp_us-to-tsp.ts"

  port=$(free_port)
  run_peer_send_recv "udp/tsp-to-us" tsp transparent \
    "udp://127.0.0.1:$port" -- \
    tsp -I file "$GEN_FILE" -P regulate -O ip "127.0.0.1:$port"
}

rist_cells() {
  local port

  port=$(free_port)
  run_send_peer_recv "rist/us-to-ffmpeg" ffmpeg remux \
    "rist://127.0.0.1:$port" "$WORK/rist_us-to-ffmpeg.ts" -- \
    ffmpeg -y -loglevel warning -i "rist://@0.0.0.0:$port" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/rist_us-to-ffmpeg.ts"

  port=$(free_port)
  run_peer_send_recv "rist/ffmpeg-to-us" ffmpeg remux \
    "rist://@0.0.0.0:$port" -- \
    ffmpeg -y -re -loglevel warning -i "$GEN_FILE" -c copy -copy_unknown -f mpegts \
    "rist://127.0.0.1:$port"

  port=$(free_port)
  run_send_peer_recv "rist/us-to-tsp" tsp transparent \
    "rist://127.0.0.1:$port" "$WORK/rist_us-to-tsp.ts" -- \
    tsp -I rist "rist://@0.0.0.0:$port" -O file "$WORK/rist_us-to-tsp.ts"

  port=$(free_port)
  run_peer_send_recv "rist/tsp-to-us" tsp transparent \
    "rist://@0.0.0.0:$port" -- \
    tsp -I file "$GEN_FILE" -P regulate -O rist "rist://127.0.0.1:$port"
}

tcp_cells() {
  local port

  # ffmpeg listens (`?listen=1`); we connect as the caller.
  port=$(free_port tcp)
  run_send_peer_recv "tcp/us-to-ffmpeg" ffmpeg remux \
    "tcp://127.0.0.1:$port" "$WORK/tcp_us-to-ffmpeg.ts" -- \
    ffmpeg -y -loglevel warning -i "tcp://0.0.0.0:$port?listen=1" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/tcp_us-to-ffmpeg.ts"

  # We listen; ffmpeg connects as a plain (non-listen) caller.
  port=$(free_port tcp)
  run_peer_send_recv "tcp/ffmpeg-to-us" ffmpeg remux \
    "tcp://0.0.0.0:$port?listen=1" -- \
    ffmpeg -y -re -loglevel warning -i "$GEN_FILE" -c copy -copy_unknown -f mpegts \
    "tcp://127.0.0.1:$port"
}

hls_cells() {
  local port

  port=$(free_port tcp)
  run_serve_peer_pull "hls/ffmpeg-pull" ffmpeg remux \
    "hls://127.0.0.1:$port" "$WORK/hls_ffmpeg-pull.ts" -- \
    ffmpeg -y -loglevel warning -i "http://127.0.0.1:$port/playlist.m3u8" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/hls_ffmpeg-pull.ts"

  port=$(free_port tcp)
  run_serve_peer_pull "hls/tsp-pull" tsp remux \
    "hls://127.0.0.1:$port" "$WORK/hls_tsp-pull.ts" -- \
    tsp -I hls "http://127.0.0.1:$port/playlist.m3u8" -O file "$WORK/hls_tsp-pull.ts"
}

# The credential the two Digest cells use: a fixed test constant, never a
# real secret. It is in the cell's URLs and so in the peer's command line
# for the cell's duration; every logged line goes through redact_creds.
RTSP_CELL_USER=interop-user
RTSP_CELL_PASS=interop-pass-0123

rtsp_cells() {
  local port

  port=$(free_port tcp)
  run_serve_peer_pull "rtsp-serve/ffmpeg-pull" ffmpeg remux \
    "rtsp://127.0.0.1:$port/mount" "$WORK/rtsp-serve_ffmpeg-pull.ts" -- \
    ffmpeg -y -loglevel warning -rtsp_transport tcp \
    -i "rtsp://127.0.0.1:$port/mount" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/rtsp-serve_ffmpeg-pull.ts"

  port=$(free_port tcp)
  run_serve_peer_probe "rtsp-serve/vlc-probe" cvlc \
    "rtsp://127.0.0.1:$port/mount" -- \
    cvlc --intf dummy --play-and-exit --no-audio \
    "--run-time=$SECONDS_ARG" "rtsp://127.0.0.1:$port/mount"

  # GStreamer pulls from a server that asks for a credential. rtspsrc
  # answers the Digest challenge in the RFC 2069 form (no qop), which the
  # server takes only when told to; the harness's serve mode asks for
  # Digest MD5 whenever the URL names a user. A peer the server turns
  # away (a 401) writes nothing, so the cell fails on a wrong password.
  port=$(free_port tcp)
  run_serve_peer_pull "rtsp-serve/gst-pull-digest" gst-launch-1.0 remux \
    "rtsp://$RTSP_CELL_USER:$RTSP_CELL_PASS@127.0.0.1:$port/mount" \
    "$WORK/rtsp-serve_gst-pull-digest.ts" -- \
    gst-launch-1.0 -e -q rtspsrc \
    "location=rtsp://$RTSP_CELL_USER:$RTSP_CELL_PASS@127.0.0.1:$port/mount" protocols=tcp ! \
    rtpmp2tdepay ! filesink "location=$WORK/rtsp-serve_gst-pull-digest.ts"

  # Best-effort: peer-to-peer only (vlc serves, ffmpeg consumes) — our
  # own `recv`/transport::make_recv has no rtsp:// connect-side support
  # (see transport.rs's scheme dispatch: srt/udp/tcp/rist only), so
  # there is no way for tst-interop itself to be the RTSP client here.
  # "us" only brackets this cell (gen the source file / verify the
  # capture); expect flakiness (VLC's --sout RTSP serving is fiddly) —
  # wired as `known_flaky` in expectations.toml.
  cell_selected "rtsp-consume/vlc-serve-ffmpeg-pull" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "rtsp-consume/vlc-serve-ffmpeg-pull"; return 0; fi
  if ! have cvlc || ! have ffmpeg; then
    local missing="cvlc and/or ffmpeg"
    emit_skipped "rtsp-consume/vlc-serve-ffmpeg-pull" "vlc+ffmpeg" n/a remux \
      "$missing not installed on this box"
    return 0
  fi
  port=$(free_port tcp)
  local log="$LOGS_DIR/$(slug "rtsp-consume/vlc-serve-ffmpeg-pull").log"
  : >"$log"
  local budget
  budget=$(cell_timeout "$SECONDS_ARG")
  {
    echo "=== cell: rtsp-consume/vlc-serve-ffmpeg-pull (tier=remux, profile=$PROFILE) ==="
    echo "--- peer: vlc serves \$GEN_FILE over RTSP ---"
  } >>"$log"
  timeout --kill-after=5 "${budget}s" \
    cvlc "$GEN_FILE" --intf dummy --sout "#rtp{sdp=rtsp://:$port/s}" \
    >>"$log" 2>&1 &
  local vlc_pid=$!
  sleep "$SETTLE"

  local out="$WORK/rtsp-consume_vlc-serve-ffmpeg-pull.ts"
  echo "--- peer: ffmpeg pulls rtsp://127.0.0.1:$port/s -> $out ---" >>"$log"
  local ff_rc=0
  timeout --kill-after=5 "${budget}s" \
    ffmpeg -y -loglevel warning -rtsp_transport tcp -i "rtsp://127.0.0.1:$port/s" \
    -map 0 -c copy -copy_unknown -f mpegts "$out" \
    >>"$log" 2>&1 || ff_rc=$?

  local vlc_rc=0
  wait "$vlc_pid" || vlc_rc=$?
  echo "--- exit codes: ffmpeg=$ff_rc vlc=$vlc_rc ---" >>"$log"

  if [[ ! -s "$out" ]]; then
    emit_fail "rtsp-consume/vlc-serve-ffmpeg-pull" "vlc+ffmpeg" n/a remux "$log" - \
      "ffmpeg produced no (or empty) capture (ffmpeg exit $ff_rc, vlc exit $vlc_rc)"
    return 0
  fi
  local vjson="$WORK/rtsp-consume_vlc-serve-ffmpeg-pull-verify.json"
  local vrc=0
  timeout --kill-after=5 "${budget}s" \
    "$BIN" verify --file "$out" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$vjson" \
    >>"$log" 2>&1 || vrc=$?
  local mjson="$WORK/rtsp-consume_vlc-serve-ffmpeg-pull-metrics.json"
  metrics_only "$vjson" "$mjson"
  if [[ $vrc -eq 0 ]]; then
    emit_pass "rtsp-consume/vlc-serve-ffmpeg-pull" "vlc+ffmpeg" n/a remux "$log" "$mjson"
  else
    # Guarded (see run_send_peer_recv's comment) — $vjson can be
    # truncated/malformed if `verify` itself was the process killed by
    # `timeout --kill-after` above.
    local verify_failures
    verify_failures=$(jq -r '.failures | join("; ")' "$vjson" 2>/dev/null) || verify_failures="(unparseable failures list)"
    emit_fail "rtsp-consume/vlc-serve-ffmpeg-pull" "vlc+ffmpeg" n/a remux "$log" "$mjson" \
      "verify FAILed against ffmpeg's captured file: $verify_failures"
  fi
}

# The peer PUBLISHES (RTSP ANNOUNCE + RECORD) into our RtspServer's
# publish mount; `recv` judges what the mount delivers. The harness-only
# `rtsp-publish://host:port/mount` scheme binds the server inside `recv`
# itself, so run_peer_send_recv's recv-first ordering is exactly the
# shape these need. A publisher that ends leaves the mount open and
# silent: the capture ends on recv's own deadline, not on TEARDOWN.
rtsp_publish_cells() {
  local port

  # ffmpeg publishes in no cell here (in gst-push-two-readers it only
  # reads). Its RTSP muxer cannot publish this
  # harness's stream: it reads the picture size from the H.264 SPS, the
  # generator's minimal SPS yields none, and the muxer stops with
  # "dimensions not set" before OPTIONS (ffmpeg 6.1.1-3ubuntu5). A real
  # SPS makes every decode/* probe start decoding the synthetic slices
  # and fail, so the generator keeps its SPS and ffmpeg's publisher
  # evidence stays manual — see README.md's gap item 10.

  # rtspclientsink payloads its input itself (it picks rtpmp2tpay /
  # rtph264pay / rtpklvpay by caps); a payloader's RTP output does not
  # link into it. RFC 2250 MP2T (PT 33) passthrough: the server hands
  # the TS packets on untouched, so the whole stream must arrive
  # byte-identical.
  port=$(free_port tcp)
  run_peer_send_recv "rtsp-publish/gst-push-mp2t" gst-launch-1.0 transparent \
    "rtsp-publish://127.0.0.1:$port/mount" -- \
    gst-launch-1.0 filesrc "location=$GEN_FILE" ! tsparse set-timestamps=true ! \
    rtspclientsink "location=rtsp://127.0.0.1:$port/mount" protocols=tcp

  # The same push to a mount that asks for Digest credentials: the
  # publisher answers the 401 with the RFC 2069 form GStreamer sends (the
  # server takes it because the harness's server is told to), and the
  # stream must arrive byte-identical as in the open cell.
  port=$(free_port tcp)
  run_peer_send_recv "rtsp-publish/gst-push-digest" gst-launch-1.0 transparent \
    "rtsp-publish://$RTSP_CELL_USER:$RTSP_CELL_PASS@127.0.0.1:$port/mount" -- \
    gst-launch-1.0 filesrc "location=$GEN_FILE" ! tsparse set-timestamps=true ! \
    rtspclientsink "location=rtsp://$RTSP_CELL_USER:$RTSP_CELL_PASS@127.0.0.1:$port/mount" protocols=tcp

  # Elementary streams: H.264 (RFC 6184) + KLV (RFC 6597) on one
  # session, re-muxed by the server onto its own PIDs (video 0x100, KLV
  # 0x101 as PrivateData with a PTS), so the cell is judged `--remuxed`:
  # every content oracle runs, the generator-layout ones are skipped and
  # named in the recv report's `skipped_oracles`. KLV over RTP needs a
  # per-unit timestamp, and baseline's asynchronous KLV PES carries no PTS:
  # tsdemux would hand rtpklvpay untimed buffers, every KLV RTP packet
  # would carry one timestamp, and the server could not place the units
  # on the video timeline. So this cell pushes a klv-sync file (same
  # H.264 video, KLV in PES with a PTS), generated here, and judges the
  # capture against klv-sync, still recorded on the baseline axis. The
  # server re-muxes KLV as PrivateData, so the carriage-kind check is
  # one of the layout oracles `--remuxed` skips. A remux verdict holds
  # KLV only to a count floor, so --klv-digest-of also holds the
  # received KLV set digest to the source file's: a lost or altered
  # record fails the cell.
  local es_src="$WORK/rtsp-publish_gst-push-es-klv-src.ts"
  if [[ -z "${DECLARE_ONLY:-}" ]] && cell_selected "rtsp-publish/gst-push-es-klv"; then
    timeout --kill-after=5 "$(cell_timeout "$SECONDS_ARG")s" \
      "$BIN" gen --profile klv-sync --seconds "$SECONDS_ARG" --out "$es_src" --au-sizes "$AU_SIZES"
  fi
  port=$(free_port tcp)
  run_peer_send_recv "rtsp-publish/gst-push-es-klv" gst-launch-1.0 remux \
    "rtsp-publish://127.0.0.1:$port/mount" --remuxed --expect klv-sync --klv-digest-of "$es_src" --klv-placement 1 -- \
    gst-launch-1.0 filesrc "location=$es_src" ! tsdemux name=d \
    d. ! queue ! h264parse ! s.sink_0 \
    d. ! queue ! meta/x-klv ! s.sink_1 \
    rtspclientsink name=s "location=rtsp://127.0.0.1:$port/mount" protocols=tcp

  rtsp_publish_two_readers
}

# How long rtsp-publish/gst-push-two-readers waits for each reader's
# "PLAY answered" log line. Both waits plus SETTLE must stay under the 15 s
# `recv` allows for its first packet, since the publisher starts after them.
RTSP_READER_READY_WAIT=5

# rtsp-publish/gst-push-two-readers: the gst-push-mp2t push, with GStreamer
# and ffmpeg pulling the same mount while `recv` takes it on the application
# side. The mount answers a reader before any publisher is there, so both
# readers are playing when the first packet arrives and each must have the
# whole stream.
#
# GStreamer's file is held to the transparent tier: `verify --file` passes
# and its SHA-256 equals the source's. `recv` is held to the same digest and
# to no frame dropped for a reader, which tells a loss on the way in from one
# on the way out. ffmpeg is judged on video access units alone: it re-muxes,
# cuts every KLV record short (gap item 1) and does not write the last access
# unit (ffmpeg 6.1.1), so its `verify` verdict is logged and its count must
# reach the source's minus one. That is decided here and not by an
# expectations row, which would excuse the byte-exact part of the cell too.
rtsp_publish_two_readers() {
  local id="rtsp-publish/gst-push-two-readers" peer="gst-launch-1.0+ffmpeg" tier=transparent
  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have gst-launch-1.0 || ! have ffmpeg; then
    emit_skipped "$id" "$peer" recv "$tier" "gst-launch-1.0 and/or ffmpeg not installed on this box"
    return 0
  fi
  local port log budget base
  port=$(free_port tcp)
  log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  budget=$(cell_timeout "$SECONDS_ARG")
  base="$WORK/$(slug "$id")"
  local url="rtsp://127.0.0.1:$port/mount"
  local recv_json="$base-recv.json" gst_out="$base-gst.ts" ff_out="$base-ffmpeg.ts"
  local gst_log="$base-gst.log" ff_log="$base-ffmpeg.log"
  local gst_vjson="$base-gst-verify.json" ff_vjson="$base-ffmpeg-verify.json"
  rm -f "$recv_json" "$gst_out" "$ff_out" "$gst_log" "$ff_log" "$gst_vjson" "$ff_vjson"

  echo "=== cell: $id (tier=$tier, profile=$PROFILE) ===" >>"$log"
  echo "--- us: recv (listening on rtsp-publish://127.0.0.1:$port/mount, expect $PROFILE) ---" >>"$log"
  timeout --kill-after=5 "${budget}s" \
    "$BIN" recv --url "rtsp-publish://127.0.0.1:$port/mount" --expect "$PROFILE" \
    --seconds "$SECONDS_ARG" --json "$recv_json" --strict \
    >>"$log" 2>&1 &
  local recv_pid=$!
  sleep "$SETTLE"

  timeout --kill-after=5 "${budget}s" \
    gst-launch-1.0 -f -e rtspsrc "location=$url" protocols=tcp ! \
    rtpmp2tdepay ! filesink "location=$gst_out" \
    >"$gst_log" 2>&1 &
  local gst_pid=$!
  # -loglevel trace: ffmpeg reports nothing between sending PLAY and its
  # first packet at any lower level.
  timeout --kill-after=5 "${budget}s" \
    ffmpeg -y -loglevel trace -rtsp_transport tcp -i "$url" \
    -map 0 -c copy -copy_unknown -f mpegts "$ff_out" \
    >"$ff_log" 2>&1 &
  local ff_pid=$!

  # Both lines are printed once PLAY has been answered: GStreamer's by name,
  # ffmpeg's as it starts to wait for its first interleaved packet.
  local -a late=()
  wait_for_line "$gst_log" 'Sent PLAY request' "$RTSP_READER_READY_WAIT" "$gst_pid" ||
    late+=("GStreamer was not playing when the publisher started: it may have missed the first packets")
  wait_for_line "$ff_log" 'tcp_read_packet:' "$RTSP_READER_READY_WAIT" "$ff_pid" ||
    late+=("ffmpeg was not playing when the publisher started: it may have missed the first packets")

  echo "--- peer: gst-launch-1.0 publishes $GEN_FILE to $url (readers not playing yet: ${#late[@]}) ---" >>"$log"
  # Logged on a PASS too: a reader whose ready line never comes costs the wait
  # on every run without failing the cell.
  [[ ${#late[@]} -eq 0 ]] || printf -- '--- late reader: %s ---\n' "${late[@]}" >>"$log"
  local pub_rc=0 recv_rc=0 gst_rc=0 ff_rc=0
  timeout --kill-after=5 "${budget}s" \
    gst-launch-1.0 filesrc "location=$GEN_FILE" ! tsparse set-timestamps=true ! \
    rtspclientsink "location=$url" protocols=tcp \
    >>"$log" 2>&1 || pub_rc=$?
  # `recv` ends on its own deadline, and its server's end ends both readers.
  wait "$recv_pid" || recv_rc=$?
  wait "$gst_pid" || gst_rc=$?
  wait "$ff_pid" || ff_rc=$?
  {
    echo "--- peer: gst-launch-1.0 pulls $url -> $gst_out ---"
    cat "$gst_log"
    echo "--- peer: ffmpeg pulls $url -> $ff_out (its per-byte and per-packet trace lines left out) ---"
    grep -Ev ' (ret=-?[0-9]+ c=|tcp_read_packet:|id=[0-9]+ len=|pid=[0-9a-f]+ )|^\]|^\[h264 @|Last message repeated' "$ff_log" || true
    echo "--- exit codes: publisher=$pub_rc recv=$recv_rc gst-launch-1.0=$gst_rc ffmpeg=$ff_rc ---"
  } >>"$log"

  # Guarded jq reads, as in run_peer_send_recv: a missing or truncated JSON
  # file is a failure reason, and two empty digests never compare equal.
  local -a reasons=()
  local pass hash dropped failures
  pass=$(jq -r '.pass' "$recv_json" 2>/dev/null) || pass=""
  hash=$(jq -r '.metrics.stream_sha256' "$recv_json" 2>/dev/null) || hash=""
  dropped=$(jq -r '.publish_mount.frames_dropped_readers // empty' "$recv_json" 2>/dev/null) || dropped=""
  echo "--- recv: stream SHA-256 ${hash:-<none>} (source $GEN_STREAM_SHA), frames dropped for readers ${dropped:-<none>} ---" >>"$log"
  if [[ "$pass" != "true" ]]; then
    failures=$(jq -r '.failures | join("; ")' "$recv_json" 2>/dev/null) || failures="no readable JSON report"
    reasons+=("recv FAILed (exit $recv_rc, publisher exit $pub_rc): ${failures:-no readable JSON report}")
  fi
  if [[ -z "$hash" || "$hash" != "$GEN_STREAM_SHA" ]]; then
    reasons+=("recv: stream_sha256 mismatch (source $GEN_STREAM_SHA, received ${hash:-<unparseable>})")
  fi
  if [[ "$dropped" != 0 ]]; then
    reasons+=("the mount dropped ${dropped:-<unparseable>} frames for its readers, want 0")
  fi

  local vrc=0
  timeout --kill-after=5 "${budget}s" \
    "$BIN" verify --file "$gst_out" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$gst_vjson" \
    >>"$log" 2>&1 || vrc=$?
  hash=$(jq -r '.metrics.stream_sha256' "$gst_vjson" 2>/dev/null) || hash=""
  echo "--- GStreamer: verify exit $vrc, stream SHA-256 ${hash:-<none>} (source $GEN_STREAM_SHA) ---" >>"$log"
  if [[ $vrc -ne 0 ]]; then
    failures=$(jq -r '.failures | join("; ")' "$gst_vjson" 2>/dev/null) || failures=""
    reasons+=("GStreamer: verify FAILed against the pulled file (reader exit $gst_rc): ${failures:-no readable JSON report}")
  fi
  if [[ -z "$hash" || "$hash" != "$GEN_STREAM_SHA" ]]; then
    reasons+=("GStreamer: stream_sha256 mismatch (source $GEN_STREAM_SHA, pulled ${hash:-<unparseable>})")
  fi

  local src_aus ff_aus
  vrc=0
  timeout --kill-after=5 "${budget}s" \
    "$BIN" verify --file "$ff_out" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$ff_vjson" \
    >>"$log" 2>&1 || vrc=$?
  src_aus=$(jq -r '.metrics.video_aus' "$GEN_VERIFY_JSON" 2>/dev/null) || src_aus=""
  ff_aus=$(jq -r '.metrics.video_aus' "$ff_vjson" 2>/dev/null) || ff_aus=""
  echo "--- ffmpeg: video only: ffmpeg writes no intact KLV here; ${ff_aus:-<none>} of ${src_aus:-<none>} video access units (verify exit $vrc, not judged) ---" >>"$log"
  if [[ ! "$src_aus" =~ ^[0-9]+$ || ! "$ff_aus" =~ ^[0-9]+$ ]]; then
    reasons+=("ffmpeg: no video count to compare (source ${src_aus:-<unparseable>}, pulled ${ff_aus:-<unparseable>}, reader exit $ff_rc)")
  elif ((ff_aus == 0 || ff_aus < src_aus - 1)); then
    reasons+=("ffmpeg: $ff_aus video access units, want at least $((src_aus - 1)) of the source's $src_aus (reader exit $ff_rc)")
  fi

  local mjson="$base-metrics.json"
  metrics_only "$gst_vjson" "$mjson"
  # The mount's own counters go on the record, as in run_peer_send_recv.
  if [[ -s "$mjson" ]] && jq -e '.publish_mount != null' "$recv_json" >/dev/null 2>&1; then
    jq --slurpfile r "$recv_json" '. + {publish_mount: $r[0].publish_mount}' \
      "$mjson" >"$mjson.tmp" 2>/dev/null && mv "$mjson.tmp" "$mjson" || rm -f "$mjson.tmp"
  fi
  if [[ ${#reasons[@]} -eq 0 ]]; then
    emit_pass "$id" "$peer" recv "$tier" "$log" "$mjson"
  else
    emit_fail "$id" "$peer" recv "$tier" "$log" "$mjson" "${reasons[@]}" "${late[@]}"
  fi
}

# The rtsp-push/* cells: OUR client publishes (ANNOUNCE, SETUP
# mode=record, RECORD, RTP over TCP-interleaved) to a third-party RTSP
# server. mediamtx is a relay, so its cells have three parties: mediamtx,
# our push, and a reader that pulls the stream back from mediamtx and
# writes the file the cell judges.
#
# A reader can attach only once the publisher is recording (before that
# mediamtx answers its DESCRIBE 404), and mediamtx forwards only what
# arrives after the reader's PLAY. So the push holds its first packet
# for RTSP_PUSH_START_DELAY after RECORD, prints its "RTSP push recording"
# line, and the cell starts the reader on that line: the reader sees the
# stream from its first packet. mediamtx closes a publisher that sends
# nothing for 10 s, so the delay stays well under that.
RTSP_PUSH_START_DELAY=3
# How long a cell waits for mediamtx's listener line, and for the push's
# "recording" line.
RTSP_PUSH_READY_WAIT=10
# How long the push keeps its session open after the last packet, before
# TEARDOWN: mediamtx ends its readers as soon as the publisher's TEARDOWN
# arrives (its last packets to them observed only 3 ms earlier), so a
# reader that must have the stream's tail gets it in this time.
RTSP_PUSH_HOLD=1

# reader_attach <log> <reader_pid> — wait for mediamtx to log a reader on
# the path (or for the reader to exit) and print how long after the push's
# "recording" line that was: seconds, or "never". RTSP_PUSH_RECORDED_AT
# holds the push's own time for that line. Logged in the cell, and named in a
# failure, so a reader that attached after the start delay (and so missed
# the first packets) is told apart from a push that lost them.
RTSP_PUSH_RECORDED_AT=""
# recorded_at <log> — the push's own wall-clock time (epoch seconds) from
# its "RTSP push recording to URL at T" line, so the attach gap does not
# start at the cell's next poll of the log; this script's clock when the
# line carries none.
recorded_at() {
  local t
  t=$(sed -n 's/^\(send\|push-es\): RTSP push recording to .* at \([0-9][0-9]*\.[0-9][0-9]*\)$/\2/p' "$1" | head -n 1)
  echo "${t:-$(date +%s.%N)}"
}
reader_attach() {
  local log=$1 pid=$2
  if wait_for_line "$log" "is reading from path" \
    $((RTSP_PUSH_START_DELAY + RTSP_PUSH_READY_WAIT)) "$pid"; then
    awk -v a="$RTSP_PUSH_RECORDED_AT" -v b="$(date +%s.%N)" 'BEGIN { printf "%.2f", b - a }'
  else
    echo never
  fi
}

# late_reader_reason <gap> — a failure line when the reader attached after
# the start delay (or never), nothing otherwise.
late_reader_reason() {
  local gap=$1
  if [[ "$gap" == never ]] || awk -v g="$gap" -v d="$RTSP_PUSH_START_DELAY" 'BEGIN { exit !(g >= d) }'; then
    echo "the reader attached ${gap} s after RECORD, not inside the ${RTSP_PUSH_START_DELAY} s start delay: it missed the first packets"
  fi
}

# wait_for_line <file> <pattern> <seconds> [pid] — 0 once <file> holds a
# line matching the extended regex <pattern>; 1 after <seconds>, or as
# soon as process <pid> (when given) has exited without writing it.
wait_for_line() {
  local file=$1 pattern=$2 secs=$3 pid=${4:-}
  local deadline=$((SECONDS + secs))
  while ((SECONDS < deadline)); do
    grep -Eq "$pattern" "$file" 2>/dev/null && return 0
    if [[ -n "$pid" ]] && ! kill -0 "$pid" 2>/dev/null; then
      grep -Eq "$pattern" "$file" 2>/dev/null
      return
    fi
    sleep 0.1
  done
  return 1
}

# start_mediamtx <port> <log> <budget> — write a config with RTSP on
# 127.0.0.1:<port> over TCP only and every other protocol and listener
# off, start mediamtx under `timeout <budget>` with its log appended to
# <log>, and wait for its listener line. Sets MTX_PID (the `timeout`
# process; killing it stops mediamtx). Returns 1, with mediamtx stopped,
# when no listener line came in RTSP_PUSH_READY_WAIT seconds.
#
# The default path config lets anyone publish and relays an MPEG-TS
# track as it arrives (`rtspDemuxMpegts` stays off). mediamtx reloads a
# config file that changes, so each cell writes its own.
MTX_PID=""
start_mediamtx() {
  local port=$1 log=$2 budget=$3
  local cfg="$WORK/mediamtx-$port.yml"
  cat >"$cfg" <<EOF
logLevel: info
logDestinations: [stdout]
api: false
metrics: false
pprof: false
playback: false
rtsp: true
rtspTransports: [tcp]
rtspAddress: 127.0.0.1:$port
rtmp: false
hls: false
webrtc: false
srt: false
moq: false
paths:
  all_others:
EOF
  echo "--- peer: mediamtx on 127.0.0.1:$port ($cfg) ---" >>"$log"
  timeout --kill-after=5 "${budget}s" mediamtx "$cfg" >>"$log" 2>&1 &
  MTX_PID=$!
  # v1.21.4 logs "[RTSP] started with listeners on 127.0.0.1:PORT (TCP/RTSP)";
  # matching the address keeps the wait independent of that wording.
  if ! wait_for_line "$log" "RTSP\\].*127\\.0\\.0\\.1:$port" "$RTSP_PUSH_READY_WAIT" "$MTX_PID"; then
    stop_mediamtx
    return 1
  fi
}

# stop_mediamtx — stop the mediamtx start_mediamtx started (SIGTERM via
# its `timeout`, which the timeout's own --kill-after backs up) and reap
# it.
stop_mediamtx() {
  [[ -n "$MTX_PID" ]] || return 0
  kill "$MTX_PID" 2>/dev/null || true
  wait "$MTX_PID" 2>/dev/null || true
  MTX_PID=""
}

rtsp_push_cells() {
  local port

  # ffmpeg as the server: `-rtsp_flags listen` takes one publish and
  # writes it out. Its listener binds a moment after it starts and serves
  # exactly one connection, so it cannot be probed for readiness (a probe
  # would spend that connection): our push retries a refused connect
  # instead. It answers TEARDOWN 501 and keeps recording until the
  # connection closes, so `send --push` reports that refusal as a warning
  # and closes; it has no idle timeout of its own, so the run_send_peer_recv
  # `timeout` around it is the watchdog. Its exit status is 0 whatever
  # happened: the file is the verdict, judged at ffmpeg's re-mux tier. Its
  # re-mux drops this profile's KLV (an expectations row excuses that
  # verify line), so the video count is gated on a line of its own.
  port=$(free_port tcp)
  run_send_peer_recv "rtsp-push/us-to-ffmpeg-listen" ffmpeg remux \
    "rtsp://127.0.0.1:$port/live" "$WORK/rtsp-push_us-to-ffmpeg-listen.ts" \
    --send-flag --push --send-flag --connect-retry --send-flag 10 --video-floor-from-send -- \
    ffmpeg -y -loglevel warning -rtsp_flags listen -rtsp_transport tcp \
    -i "rtsp://127.0.0.1:$port/live" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/rtsp-push_us-to-ffmpeg-listen.ts"

  rtsp_push_mediamtx_mp2t
  rtsp_push_mediamtx_es_klv
}

# rtsp-push/us-to-mediamtx-mp2t: `send --push` publishes the profile's
# MPEG-TS (RFC 2250, 7 TS packets per RTP packet) to mediamtx, which relays
# an MPEG-TS track unchanged; GStreamer pulls it back and `rtpmp2tdepay`
# writes the TS packets as they came, so the cell is transparent: the
# pulled file's SHA-256 must equal the sent stream's, and `verify --file`
# must pass on it. The reader attaches during the push's start delay, so
# it has the first packet; the push holds its session RTSP_PUSH_HOLD after
# the last packet before TEARDOWN, so the reader has the tail. The
# reader runs with latency=0 and -f, as in the elementary cell below; with
# one track the pad race described there cannot happen, but a loopback
# reader needs no jitter delay either way. ffmpeg is not the reader here:
# its re-mux drops this profile's KLV (gap item 1), which would leave the
# cell judging ffmpeg instead of the push.
rtsp_push_mediamtx_mp2t() {
  local id="rtsp-push/us-to-mediamtx-mp2t" peer="mediamtx+gst-launch-1.0" tier=transparent
  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have mediamtx || ! have gst-launch-1.0; then
    emit_skipped "$id" "$peer" send "$tier" "mediamtx and/or gst-launch-1.0 not installed on this box"
    return 0
  fi
  local port log budget
  port=$(free_port tcp)
  log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  budget=$(cell_timeout "$SECONDS_ARG")
  echo "=== cell: $id (tier=$tier, profile=$PROFILE) ===" >>"$log"
  if ! start_mediamtx "$port" "$log" "$budget"; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "mediamtx did not open its RTSP listener"
    return 0
  fi

  local url="rtsp://127.0.0.1:$port/live"
  local out="$WORK/$(slug "$id").ts" send_json="$WORK/$(slug "$id")-send.json"
  rm -f "$out" "$send_json"
  echo "--- us: send --push ($url, start delay ${RTSP_PUSH_START_DELAY}s, hold ${RTSP_PUSH_HOLD}s) ---" >>"$log"
  timeout --kill-after=3 "${budget}s" \
    "$BIN" send --push --profile "$PROFILE" --url "$url" --seconds "$SECONDS_ARG" \
    --json "$send_json" --au-sizes "$AU_SIZES" --start-delay "$RTSP_PUSH_START_DELAY" \
    --hold "$RTSP_PUSH_HOLD" \
    >>"$log" 2>&1 &
  local send_pid=$!
  local gst_rc=0 attach_gap=never
  if wait_for_line "$log" '^send: RTSP push recording' "$RTSP_PUSH_READY_WAIT" "$send_pid"; then
    RTSP_PUSH_RECORDED_AT=$(recorded_at "$log")
    echo "--- peer: gst-launch-1.0 pulls $url -> $out ---" >>"$log"
    # -e: the server's close after our TEARDOWN ends the run with EOS, so
    # the file is flushed.
    timeout --kill-after=5 "${budget}s" \
      gst-launch-1.0 -f -e rtspsrc "location=$url" protocols=tcp latency=0 ! \
      rtpmp2tdepay ! filesink "location=$out" \
      >>"$log" 2>&1 &
    local reader_pid=$!
    attach_gap=$(reader_attach "$log" "$reader_pid")
    echo "--- reader attached ${attach_gap} s after the push's recording line (start delay ${RTSP_PUSH_START_DELAY} s) ---" >>"$log"
    wait "$reader_pid" || gst_rc=$?
  else
    echo "--- the push never reported recording; no reader started ---" >>"$log"
  fi
  local send_rc=0
  wait "$send_pid" || send_rc=$?
  stop_mediamtx
  echo "--- exit codes: send=$send_rc gst-launch-1.0=$gst_rc ---" >>"$log"

  if [[ $send_rc -ne 0 ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "our send --push failed (exit $send_rc) — see log"
    return 0
  fi
  local late
  late=$(late_reader_reason "$attach_gap")
  if [[ ! -s "$out" ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - \
      "gst-launch-1.0 produced no (or empty) capture (exit $gst_rc)" ${late:+"$late"}
    return 0
  fi
  local vjson="$WORK/$(slug "$id")-verify.json" vrc=0
  timeout --kill-after=5 "${budget}s" \
    "$BIN" verify --file "$out" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$vjson" \
    >>"$log" 2>&1 || vrc=$?
  # Guarded jq reads, as in run_send_peer_recv: a truncated JSON file must
  # be a failure reason, never an abort of the whole matrix, and two
  # unreadable hashes must never compare equal.
  local -a reasons=()
  if [[ $vrc -ne 0 ]]; then
    local verify_failures
    verify_failures=$(jq -r '.failures | join("; ")' "$vjson" 2>/dev/null) || verify_failures="(unparseable failures list)"
    reasons+=("verify FAILed against the pulled file: $verify_failures")
  fi
  local sent_hash got_hash
  sent_hash=$(jq -r '.stream_sha256' "$send_json" 2>/dev/null) || sent_hash=""
  got_hash=$(jq -r '.metrics.stream_sha256' "$vjson" 2>/dev/null) || got_hash=""
  echo "--- stream SHA-256: sent ${sent_hash:-<unparseable>}, pulled ${got_hash:-<unparseable>} ---" >>"$log"
  if [[ -z "$sent_hash" || -z "$got_hash" || "$sent_hash" != "$got_hash" ]]; then
    reasons+=("byte-transparent tier: stream_sha256 mismatch (sent ${sent_hash:-<unparseable>}, pulled ${got_hash:-<unparseable>})")
  fi
  [[ ${#reasons[@]} -eq 0 || -z "$late" ]] || reasons+=("$late")
  local mjson="$WORK/$(slug "$id")-metrics.json"
  metrics_only "$vjson" "$mjson"
  if [[ ${#reasons[@]} -eq 0 ]]; then
    emit_pass "$id" "$peer" send "$tier" "$log" "$mjson"
  else
    [[ $gst_rc -eq 0 ]] || reasons+=("the reader (gst-launch-1.0) exited $gst_rc: a short capture may be its crash, not a push that lost its tail")
    emit_fail "$id" "$peer" send "$tier" "$log" "$mjson" "${reasons[@]}"
  fi
}

# rtsp-push/us-to-mediamtx-es-klv: `push-es --klv` publishes a klv-sync
# file's H.264 (RFC 6184) and KLV (RFC 6597, one RTP packet per unit) as
# two elementary tracks, paced by PTS, holds its session RTSP_PUSH_HOLD
# after the last unit (as the MPEG-TS cell above), and keeps what it pushed
# as sidecar files. GStreamer pulls both tracks back from mediamtx
# (`rtph264depay`, `rtpklvdepay`) into two files; ffmpeg 6.1 cannot be the
# reader here (it finds no picture size in the generator's minimal SPS:
# "dimensions not set"). `verify-es` judges them against the sidecars:
# the pulled video is every pushed NAL unit in order, none missing
# (copies of the pushed parameter sets ahead of the first unit allowed:
# rtph264depay writes the SDP's), and the pulled KLV bytes equal the
# pushed ones. push-es first checks the units it read from the file
# against the raw TS reader's PES count, so the sidecars are not their
# own only witness.
# The file is klv-sync rather than baseline because a KLV unit over RTP
# needs a PTS, which baseline's asynchronous KLV does not carry (as for
# rtsp-publish/gst-push-es-klv); the cell is still recorded on the
# baseline axis.
rtsp_push_mediamtx_es_klv() {
  local id="rtsp-push/us-to-mediamtx-es-klv" peer="mediamtx+gst-launch-1.0" tier=remux
  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  if ! have mediamtx || ! have gst-launch-1.0; then
    emit_skipped "$id" "$peer" send "$tier" "mediamtx and/or gst-launch-1.0 not installed on this box"
    return 0
  fi
  local port log budget
  port=$(free_port tcp)
  log="$LOGS_DIR/$(slug "$id").log"
  : >"$log"
  budget=$(cell_timeout "$SECONDS_ARG")
  echo "=== cell: $id (tier=$tier, profile=$PROFILE, pushes klv-sync) ===" >>"$log"
  local src="$WORK/$(slug "$id")-src.ts"
  local gen_rc=0
  timeout --kill-after=5 "${budget}s" \
    "$BIN" gen --profile klv-sync --seconds "$SECONDS_ARG" --out "$src" --au-sizes "$AU_SIZES" \
    >>"$log" 2>&1 || gen_rc=$?
  if [[ $gen_rc -ne 0 ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "gen of the klv-sync source failed (exit $gen_rc)"
    return 0
  fi
  if ! start_mediamtx "$port" "$log" "$budget"; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "mediamtx did not open its RTSP listener"
    return 0
  fi

  local url="rtsp://127.0.0.1:$port/live"
  local pushed="$WORK/$(slug "$id")-pushed" pulled="$WORK/$(slug "$id")-pulled"
  rm -f "$pushed.h264" "$pushed.klv" "$pulled.h264" "$pulled.klv"
  echo "--- us: push-es --klv ($url, start delay ${RTSP_PUSH_START_DELAY}s, hold ${RTSP_PUSH_HOLD}s) ---" >>"$log"
  timeout --kill-after=3 "${budget}s" \
    "$BIN" push-es --url "$url" --file "$src" --out "$pushed" --klv \
    --start-delay "$RTSP_PUSH_START_DELAY" --hold "$RTSP_PUSH_HOLD" \
    >>"$log" 2>&1 &
  local push_pid=$!
  local gst_rc=0 attach_gap=never
  if wait_for_line "$log" '^push-es: RTSP push recording' "$RTSP_PUSH_READY_WAIT" "$push_pid"; then
    RTSP_PUSH_RECORDED_AT=$(recorded_at "$log")
    echo "--- peer: gst-launch-1.0 pulls $url -> $pulled.{h264,klv} ---" >>"$log"
    # A queue per branch, and caps on encoding-name: without them the
    # second track's pad finds no branch to link and rtspsrc stops with
    # not-linked. latency=0: with rtspsrc's default 2000 ms both tracks'
    # jitter buffers release their first packet on the same timer tick,
    # the two pads appear at once on two threads, and gst-launch's
    # delayed-link bookkeeping races (GStreamer 1.24.2: SIGSEGV in its
    # "Delayed linking failed" warning, 8 of 50 runs; 0 of 54 with
    # latency=0); a loopback
    # reader needs no jitter buffer delay. -f: no fault handler, so a
    # crash ends the process instead of spinning until the timeout. -e:
    # the server's close after our TEARDOWN ends the run with EOS, so
    # both files are flushed.
    timeout --kill-after=5 "${budget}s" \
      gst-launch-1.0 -f -e rtspsrc "location=$url" protocols=tcp latency=0 name=s \
      s. ! queue ! application/x-rtp,encoding-name=H264 ! rtph264depay ! \
      video/x-h264,stream-format=byte-stream ! filesink "location=$pulled.h264" \
      s. ! queue ! application/x-rtp,encoding-name=SMPTE336M ! rtpklvdepay ! \
      filesink "location=$pulled.klv" \
      >>"$log" 2>&1 &
    local reader_pid=$!
    attach_gap=$(reader_attach "$log" "$reader_pid")
    echo "--- reader attached ${attach_gap} s after the push's recording line (start delay ${RTSP_PUSH_START_DELAY} s) ---" >>"$log"
    wait "$reader_pid" || gst_rc=$?
  else
    echo "--- the push never reported recording; no reader started ---" >>"$log"
  fi
  local push_rc=0
  wait "$push_pid" || push_rc=$?
  stop_mediamtx
  echo "--- exit codes: push-es=$push_rc gst-launch-1.0=$gst_rc ---" >>"$log"

  if [[ $push_rc -ne 0 ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - "our push-es failed (exit $push_rc) — see log"
    return 0
  fi
  local late
  late=$(late_reader_reason "$attach_gap")
  if [[ ! -s "$pulled.h264" || ! -s "$pulled.klv" ]]; then
    emit_fail "$id" "$peer" send "$tier" "$log" - \
      "gst-launch-1.0 wrote no (or empty) video and/or KLV file (exit $gst_rc)" ${late:+"$late"}
    return 0
  fi
  local vrc=0
  echo "--- us: verify-es ---" >>"$log"
  timeout --kill-after=5 "${budget}s" \
    "$BIN" verify-es --pushed-h264 "$pushed.h264" --pushed-klv "$pushed.klv" \
    --pulled-h264 "$pulled.h264" --pulled-klv "$pulled.klv" \
    >>"$log" 2>&1 || vrc=$?
  if [[ $vrc -eq 0 ]]; then
    emit_pass "$id" "$peer" send "$tier" "$log" -
  else
    local why
    local crashed=""
    [[ $gst_rc -eq 0 ]] || crashed="the reader (gst-launch-1.0) exited $gst_rc: a missing tail may be its crash, not a push that lost it"
    why=$(grep '^verify-es: FAIL' "$log" | sed 's/^verify-es: FAIL //' | tr '\n' ';') || why=""
    emit_fail "$id" "$peer" send "$tier" "$log" - \
      "verify-es FAILed (exit $vrc): ${why:-see log}" ${late:+"$late"} ${crashed:+"$crashed"}
  fi
}

# whep_stderr_span <chrome_err> — one line placing the page's FRAMES
# lines on the browser's own clock: "FRAMES lines from A s to B s of a
# C s browser log". Chrome prefixes every stderr line with
# `[pid:tid:MMDD/HHMMSS.micro:LEVEL:...]`, so the first and last FRAMES
# console lines and the last line of any kind give the stall a shape
# ("stopped after 4 s of 18") that the console alone cannot.
whep_stderr_span() {
  awk '
    function secs(f,   t) { t = substr(f, 6); return substr(t, 1, 2) * 3600 + substr(t, 3, 2) * 60 + substr(t, 5) }
    match($0, /^\[[0-9]+:[0-9]+:[0-9]{4}\/[0-9]{6}\.[0-9]+:/) {
      split(substr($0, 2, RLENGTH - 2), a, ":")
      s = secs(a[3])
      if (first == "") first = s
      if (s < first) s += 86400
      last = s
      if ($0 ~ /:INFO:CONSOLE:[0-9]+\] "FRAMES /) { if (ff == "") ff = s; lf = s }
    }
    END {
      if (first == "") { print "no timestamped browser stderr line"; exit }
      if (ff == "") printf "no FRAMES line in a %.1f s browser log\n", last - first
      else printf "FRAMES lines from %.1f s to %.1f s of a %.1f s browser log\n", ff - first, lf - first, last - first
    }' "$1"
}

# run_whep_browser <id> <mp2t|opus> [video-first|audio-first]
#
# We BIND a WHEP server (`tst-interop serve-whep`) and serve $SECONDS_ARG
# of $PROFILE's KLV schedule on one mount; headless Chrome plays it with
# the reference player (docs/webrtc/, loaded unmodified by whep-page.html)
# and prints what it saw to its console, which `--enable-logging=stderr
# --log-level=0` copies to stderr as CONSOLE lines. Verdict, from those
# lines: the set of KLV records seen in the SEI equals the generator's
# KLV set digest (`verify --file $GEN_FILE`), the set seen on the data
# channel equals it too, each record's two copies carry the same (PTS, RTP
# timestamp) — the SEI copy sits inside its frame, so it is the ground
# truth for the frame the data-channel copy was bound to — the decoded
# frame count (`FRAMES`) rises from the first seconds on (video plays, not
# black), for `opus` the inbound audio packet count (`AUDIO`) rises as
# well and the PTS multiset is the schedule's, for `mp2t` no `AUDIO` line
# is printed (the audio section was answered with port 0) and every PTS is
# 0 (see the oracle's comment), and the page reported no error.
# Tier `remux`: WebRTC is not byte-transparent TS. The video is a real
# H.264 GOP, not the generator's synthetic slices, which no decoder
# accepts (README.md gap item 10; Chrome logs "Failed to parse SPS NAL
# unit" and decodes nothing) — see whep_serve.rs's module doc.
# `audio-first` makes the page add its audio transceiver before the video
# one; the offer's m= order (`MLINES`) must then start with audio.
run_whep_browser() {
  local id=$1 feed=$2 order=${3:-video-first}

  cell_selected "$id" || return 0
  if [[ -n "${DECLARE_ONLY:-}" ]]; then declare_cell "$id"; return 0; fi
  local browser
  if ! browser=$(whep_browser); then
    emit_skipped "$id" google-chrome send remux "neither google-chrome nor chromium is installed on this box"
    return 0
  fi
  warm_chrome "$browser"

  local slugged
  slugged=$(slug "$id")
  local log="$LOGS_DIR/$slugged.log"
  : >"$log"
  local port mport
  port=$(free_port tcp)
  mport=$(free_port udp)
  local -a feed_args=(--mount-kind mp2t)
  [[ "$feed" == opus ]] && feed_args=(--mount-kind elementary --opus)
  local url="whep://127.0.0.1:$port?media_port=$mport"

  {
    echo "=== cell: $id (tier=remux, profile=$PROFILE) ==="
    echo "--- browser: $browser ($("$browser" --version 2>/dev/null | head -1)) ---"
    echo "--- us: serve-whep ($url, mount /m, ${feed_args[*]}, --wait-viewer $WHEP_VIEWER_WAIT) ---"
  } >>"$log"

  local serve_json="$WORK/$slugged-whep.json" serve_out="$WORK/$slugged-serve.out"
  timeout --kill-after=5 "$(serve_timeout "$SECONDS_ARG")s" \
    "$BIN" serve-whep --url "$url" --mount /m --profile "$PROFILE" --seconds "$SECONDS_ARG" \
    --wait-viewer "$WHEP_VIEWER_WAIT" "${feed_args[@]}" --json "$serve_json" \
    >"$serve_out" 2>>"$log" &
  local serve_pid=$!
  # The server prints {"serving": ...} once bound; the browser is started
  # against it, not against a fixed settle.
  local deadline serving=""
  deadline=$(($(date +%s) + 10))
  until [[ -n "$serving" || $(date +%s) -ge $deadline ]]; do
    serving=$(jq -r '.serving // empty' "$serve_out" 2>/dev/null) || serving=""
    [[ -n "$serving" ]] || sleep 0.2
  done
  if [[ -z "$serving" ]]; then
    wait "$serve_pid" || true
    emit_fail "$id" "$browser" send remux "$log" - "serve-whep never reported its endpoint — see log"
    return 0
  fi

  # WHEP_PLAYER_URL (a local escape hatch, like --allowed-skips; never
  # set by interop.yml): run the cells against another copy of the
  # reference player, e.g. a fix under review, instead of docs/webrtc/.
  local page="file://$SCRIPT_DIR/whep-page.html?url=$serving&order=$order${WHEP_PLAYER_URL:+&player=$WHEP_PLAYER_URL}"
  # The raw stderr is kept beside the console (gzipped below, uploaded
  # with the evidence as work/*-chrome.stderr.gz): a page that goes
  # silent mid-cell while the server's counters stay healthy is a renderer
  # that died or hung, and the console alone cannot show which.
  local chrome_err="$WORK/$slugged-chrome.stderr" profile_dir="$WORK/$slugged-browser-profile"
  rm -rf "$profile_dir"
  local -a browser_cmd=("$browser" --headless=new --no-sandbox --disable-gpu
    --autoplay-policy=no-user-gesture-required --enable-logging=stderr --log-level=0
    --no-first-run --disable-background-networking --allow-file-access-from-files
    "--user-data-dir=$profile_dir" "$page")
  {
    echo "--- browser, playing $serving for $((SECONDS_ARG + WHEP_BROWSER_MARGIN))s ---"
    printf '+ '
    printf '%q ' "${browser_cmd[@]}"
    echo
  } >>"$log"
  local browser_rc=0
  timeout --kill-after=5 "$((SECONDS_ARG + WHEP_BROWSER_MARGIN))s" "${browser_cmd[@]}" \
    >/dev/null 2>"$chrome_err" || browser_rc=$?
  local serve_rc=0
  wait "$serve_pid" || serve_rc=$?

  # Chrome 155 writes `[...:INFO:CONSOLE:33] "text", source: ...` (older
  # builds `CONSOLE(33)`); keep the text of every console line.
  local console="$WORK/$slugged-console.txt"
  sed -n 's/.*:CONSOLE[^]]*\] "\(.*\)", source: .*/\1/p' "$chrome_err" >"$console"
  {
    echo "--- browser console ($(grep -c '' "$console") lines; KLV lines summarised) ---"
    grep -v '^KLV ' "$console"
    awk '$1 == "KLV" { n[$4]++ } END { for (via in n) printf "KLV via %s: %d record(s)\n", via, n[via] }' "$console"
    echo "--- exit codes: serve=$serve_rc browser=$browser_rc (124 = ran to its deadline, as intended) ---"
  } >>"$log"

  local -a reasons=()
  local mlines
  mlines=$(sed -n 's/^MLINES //p' "$console" | head -1)
  echo "--- offer m= order: ${mlines:-<not printed>} ---" >>"$log"
  if [[ "$order" == audio-first && "${mlines%% *}" != audio ]]; then
    reasons+=("the offer is not audio-first (m= order: ${mlines:-<not printed>})")
  fi
  if [[ $serve_rc -ne 0 ]]; then
    reasons+=("our serve-whep failed (exit $serve_rc) — see log")
  fi
  local page_errors
  page_errors=$(grep -c '^ERROR' "$console") || page_errors=0
  if [[ $page_errors -gt 0 ]]; then
    reasons+=("the page reported $page_errors error(s): $(grep -m1 '^ERROR' "$console")")
  fi
  if grep -q 'ERROR:CONSOLE' "$chrome_err"; then
    reasons+=("the browser logged a console error: $(grep -m1 'ERROR:CONSOLE' "$chrome_err" | sed 's/.*:CONSOLE[^]]*\] //')")
  fi
  # A renderer death, in the words Chrome 155 uses: the browser logs a
  # renderer the kernel killed as `Tab Killed: <origin>` and an OOM kill
  # as `Tab OOM-Killed Memory details: ...` (chrome/browser/ui/sad_tab.cc,
  # the first measured locally with kill -KILL on the renderer), and a
  # process that catches its own fatal signal prints `Received signal N`
  # (base/debug/stack_trace_posix.cc). A renderer that segfaults under the
  # official build's crash handler prints nothing at all (measured locally
  # with kill -SEGV: the page's ticker stops and no line follows), so the
  # FRAMES span below is the only trace of that case.
  local crash_sig
  crash_sig=$(grep -m1 -E 'Tab Killed: |Tab OOM-Killed|Received signal [0-9]+' "$chrome_err" | sed 's/^\[[^]]*\] //') || crash_sig=""
  if [[ -n "$crash_sig" ]]; then
    reasons+=("the browser logged a renderer death: $crash_sig")
  fi
  local span
  span=$(whep_stderr_span "$chrome_err")
  echo "--- browser clock: $span ---" >>"$log"

  # The generator's KLV set digest, the way run_peer_send_recv's
  # --klv-digest-of computes it; the page prints one sha256 per record
  # and carriage, and the set digest is sha256 over the sorted digests
  # (crates/tst-interop/src/verify.rs's klv_set_hash).
  local src_vjson="$WORK/$slugged-klv-src-verify.json" src_klv src_rc=0
  "$BIN" verify --file "$GEN_FILE" --expect "$PROFILE" --seconds "$SECONDS_ARG" \
    --json "$src_vjson" >>"$log" 2>&1 || src_rc=$?
  src_klv=$(jq -r '.metrics.klv_set_sha256 // ""' "$src_vjson" 2>/dev/null) || src_klv=""
  local via got count
  for via in sei dc; do
    count=$(awk -v v="$via" '$1 == "KLV" && $4 == v' "$console" | wc -l)
    # LC_ALL=C: byte order, the order klv_set_hash sorts in.
    got=$(awk -v v="$via" '$1 == "KLV" && $4 == v { print $3 }' "$console" | LC_ALL=C sort | tr -d '\n' | sha256sum | cut -d' ' -f1)
    echo "--- KLV set digest via $via: $got over $count record(s); source ${src_klv:-<none>} (verify exit $src_rc) ---" >>"$log"
    if [[ -z "$src_klv" || "$got" != "$src_klv" ]]; then
      reasons+=("KLV set digest mismatch via $via (source ${src_klv:-<unparseable>}, browser saw $count record(s) hashing to $got)")
    fi
  done

  # Frame binding: a record's data-channel copy must name the frame its
  # SEI copy rides in (the same RTP timestamp) and carry the same PTS. A
  # record missing from one carriage is already a digest mismatch above.
  local disagree
  disagree=$(awk '
    $1 == "KLV" { key = $3; val = $2 " " $5; if ($4 == "sei") sei[key] = val; else if ($4 == "dc") dc[key] = val }
    END { for (k in sei) if ((k in dc) && sei[k] != dc[k]) printf "%s: sei (pts rtp) %s, dc %s\n", substr(k, 1, 12), sei[k], dc[k] }' "$console")
  echo "--- KLV copies disagreeing on (pts, rtp timestamp): $(printf '%s' "$disagree" | grep -c .) ---" >>"$log"
  if [[ -n "$disagree" ]]; then
    reasons+=("KLV record bound to different frames by carriage: $(printf '%s' "$disagree" | sed -n 1p)")
  fi

  local pts_seen="$WORK/$slugged-klv-pts.txt" pts_want="$WORK/$slugged-klv-pts-want.txt"
  awk '$1 == "KLV" && $4 == "sei" { print $2 }' "$console" | sort -n >"$pts_seen"
  if [[ "$feed" == opus ]]; then
    # The elementary mount is pushed with the schedule's PTS: 10 Hz from 0.
    seq 0 9000 $(( (SECONDS_ARG * 10 - 1) * 9000 )) >"$pts_want"
    if ! cmp -s "$pts_seen" "$pts_want"; then
      # diff exits 1 on a difference, which would end the run here.
      reasons+=("KLV PTS multiset is not the schedule's k x 9000 (first difference: $(diff "$pts_want" "$pts_seen" | grep -m1 '^[<>]' || true))")
    fi
  else
    # Pinned behaviour (deferred-features.md, "Async KLV PTS on MP2T
    # mounts"): baseline's KLV PES carries no PTS, the demuxer reports it
    # as 0, the mount binds the record to the next frame on arrival and
    # both carriages travel with PTS 0. A record with any other PTS here
    # means the bound frame's PTS (or something else) is now used: fail,
    # read the entry, and re-pin on purpose.
    local nonzero
    nonzero=$(awk '$1 != 0' "$pts_seen" | wc -l)
    if [[ "$nonzero" -ne 0 ]]; then
      reasons+=("MP2T async KLV PTS no longer 0: $nonzero record(s) carry another PTS (first: $(awk '$1 != 0 && !n++' "$pts_seen")); the pinned behaviour changed, re-pin on purpose")
    fi
    # The mount drops audio, so the browser's audio section is answered
    # with port 0 and the page has no inbound audio to report.
    if grep -q '^AUDIO' "$console"; then
      reasons+=("an AUDIO line was printed on the audio-dropping mount: the audio section was not answered with port 0")
    fi
  fi

  local within=5 reason
  [[ $SECONDS_ARG -lt 5 ]] && within=$SECONDS_ARG
  reason=$(counter_rises FRAMES "$console" "$within" "$SECONDS_ARG")
  [[ -z "$reason" ]] || reasons+=("video not playing: $reason ($span)")
  if [[ "$feed" == opus ]]; then
    reason=$(counter_rises AUDIO "$console" "$within" "$SECONDS_ARG")
    [[ -z "$reason" ]] || reasons+=("audio not flowing: $reason")
  fi

  # Nothing reads the raw stderr again: about 300 KB per 10 s cell at
  # --log-level=0, kept gzipped for the evidence upload.
  gzip -f "$chrome_err"

  # The cell record carries no CellMetrics: nothing here is a TS capture.
  # The server/mount/session counters are in $serve_json, the console in
  # $console and the browser's stderr in $chrome_err.gz, all uploaded with
  # the evidence.
  if [[ ${#reasons[@]} -eq 0 ]]; then
    emit_pass "$id" "$browser" send remux "$log" -
  else
    emit_fail "$id" "$browser" send remux "$log" - "${reasons[@]}"
  fi
}

# The browser cells: headless Chrome plays a WHEP mount with the reference
# player. `chromium-sei-dc-klv` serves an MP2T mount (the muxed-source
# path, `push_ts`) whose audio policy drops audio, so the browser's audio
# section is answered with port 0 — the FRAMES oracle proves the video
# still plays. `chromium-opus-audio` serves an elementary mount passing a
# synthesized Opus silence stream through, and adds the AUDIO oracle.
# Both prove the in-band `klv` data channel (opened by the server, read by
# the page through ondatachannel) and the SEI carriage on a real browser.
# `chromium-audio-first` plays the same audio-dropping MP2T mount with an
# offer whose audio section comes first, the order a player that adds
# audio before video sends: the answer's candidates must sit on the first
# section of its BUNDLE group, not on the rejected audio one, or the
# browser has nothing to check and `FRAMES` stays 0.
whep_cells() {
  run_whep_browser "whep/chromium-sei-dc-klv" mp2t
  run_whep_browser "whep/chromium-opus-audio" opus
  run_whep_browser "whep/chromium-audio-first" mp2t audio-first
}

# ---------------------------------------------------------------------
# Format-axis per-profile groups
# ---------------------------------------------------------------------
# Unlike the seven *_cells functions above (transport axis, intentionally
# pinned to the "baseline" profile only — see the per-profile loop
# below), these three run once per entry in --profiles.

# analyze_cells_for_profile <profile>
analyze_cells_for_profile() {
  local profile=$1
  run_analyze_ffprobe "$profile"
  run_analyze_counter_probe tsanalyze "tsanalyze/$profile" tsanalyze_ts_line_counters_zero -- \
    tsanalyze --normalized "$GEN_FILE"
  run_analyze_counter_probe tsp "tsp-analyze/$profile" tsp_analyze_counters_zero -- \
    tsp -I file "$GEN_FILE" -P analyze -O drop
}

# decode_cells_for_profile <profile>
#
# This project's own four canonical per-player headless decode
# invocations (from its pre-release decoder-compatibility check), onto
# this profile's $GEN_FILE — cited inline in each invocation's comment.
# ffplay/vlc/gst-play-1.0 are lifted verbatim; mpv's is deliberately
# NOT verbatim (`--vo=null`, not `--no-video` — see its own comment
# below for why) but keeps the same `|| true` exit-code-ignored
# convention.
decode_cells_for_profile() {
  local profile=$1

  # ffplay: -autoexit -nodisp -loglevel error -t 1 $BASELINE
  run_decode_probe ffplay "$profile" -- \
    ffplay -autoexit -nodisp -loglevel error -t 1 "$GEN_FILE"

  # vlc: -I dummy --play-and-exit --no-audio --run-time=1 $BASELINE
  run_decode_probe vlc "$profile" -- \
    vlc -I dummy --play-and-exit --no-audio --run-time=1 "$GEN_FILE"

  # mpv: --vo=null --frames=10 --ao=null $BASELINE — NOT --no-video (see
  # lib.sh's MPV_NO_STREAMS_SELECTED doc comment for why: --no-video
  # disables video TRACK SELECTION outright, not just display, so it
  # validated nothing about the video PID at all on any profile without
  # an audio track. --vo=null discards the rendered frames but leaves
  # track selection + decode genuinely exercised — a real
  # container-acceptance probe.
  run_decode_probe mpv "$profile" -- \
    mpv --vo=null --frames=10 --ao=null "$GEN_FILE"

  # gst-play-1.0: --no-interactive --quiet $BASELINE
  run_decode_probe gst-play "$profile" -- \
    gst-play-1.0 --no-interactive --quiet "$GEN_FILE"
}

# srt_live_cells_for_profile <profile>
#
# The subset of srt_cells() the task asked for repeated across every
# profile: plain (non-encrypted, non-gst) us<->ffmpeg and us<->tsp,
# reusing the exact same shapes + peer command patterns srt_cells()
# already established — only the cell id (now 3-segment,
# "srt-live/<direction>/<profile>") and the per-cell work-file paths
# (profile-qualified, since every profile's iteration shares this one
# $WORK dir) are new.
srt_live_cells_for_profile() {
  local profile=$1
  local port

  echo "run-matrix: cell srt-live/us-to-ffmpeg/$profile" >&2
  port=$(free_port)
  run_send_peer_recv "srt-live/us-to-ffmpeg/$profile" ffmpeg remux \
    "srt://127.0.0.1:$port?mode=caller" "$WORK/srtlive_us-to-ffmpeg_$profile.ts" -- \
    ffmpeg -y -loglevel warning -i "srt://127.0.0.1:$port?mode=listener" \
    -map 0 -c copy -copy_unknown -f mpegts "$WORK/srtlive_us-to-ffmpeg_$profile.ts"

  echo "run-matrix: cell srt-live/ffmpeg-to-us/$profile" >&2
  port=$(free_port)
  run_peer_send_recv "srt-live/ffmpeg-to-us/$profile" ffmpeg remux \
    "srt://:$port?mode=listener" -- \
    ffmpeg -y -re -loglevel warning -i "$GEN_FILE" -c copy -copy_unknown -f mpegts \
    "srt://127.0.0.1:$port?mode=caller"

  echo "run-matrix: cell srt-live/us-to-tsp/$profile" >&2
  port=$(free_port)
  run_send_peer_recv "srt-live/us-to-tsp/$profile" tsp transparent \
    "srt://127.0.0.1:$port?mode=caller" "$WORK/srtlive_us-to-tsp_$profile.ts" -- \
    tsp -I srt --listener ":$port" -O file "$WORK/srtlive_us-to-tsp_$profile.ts"

  echo "run-matrix: cell srt-live/tsp-to-us/$profile" >&2
  port=$(free_port)
  run_peer_send_recv "srt-live/tsp-to-us/$profile" tsp transparent \
    "srt://:$port?mode=listener" -- \
    tsp -I file "$GEN_FILE" -P regulate -O srt --caller "127.0.0.1:$port" --linger 5
}

# run_axes_for_profile — every cell shape the current $PROFILE's
# iteration calls, both axes: transport (baseline only) + format.
# Shared by the declare pass below (DECLARE_ONLY=1, every shape records
# its id and returns before doing any real work) and the real execution
# loop, so a cell can never be declared by one path and produced by a
# different one.
run_axes_for_profile() {
  # Transport axis stays pinned to "baseline" regardless of how many
  # profiles --profiles lists — matches the 36-cell transport-axis
  # inventory (the original 25 built and verified at 8 PASS/17 FAIL/0
  # SKIPPED, plus the four rtsp-publish cells, rtsp-serve/gst-pull-digest,
  # the three rtsp-push cells and the three whep cells);
  # scaling it by profile too would multiply that count by up to 12x
  # for no new signal the format axis below doesn't already cover more
  # precisely (analyze/decode/srt-live are the per-profile probes).
  if [[ "$PROFILE" == "baseline" ]]; then
    srt_cells; udp_cells; rist_cells; tcp_cells; hls_cells; rtsp_cells
    rtsp_publish_cells
    rtsp_push_cells
    whep_cells
  fi

  # Format axis: every listed profile.
  analyze_cells_for_profile "$PROFILE"
  decode_cells_for_profile "$PROFILE"
  srt_live_cells_for_profile "$PROFILE"
}

# ---------------------------------------------------------------------
# Run every axis, once per --profiles entry
# ---------------------------------------------------------------------

IFS=',' read -r -a PROFILE_LIST <<<"$PROFILES_ARG"

# ---------------------------------------------------------------------
# Declare pass: enumerate every cell this run WILL produce, before any
# runs. GEN_FILE/GEN_STREAM_SHA are set empty so call-site argument
# expansion under `set -u` is well-defined; no shape reads them before
# its DECLARE_ONLY early-return.
# ---------------------------------------------------------------------
INVENTORY_TSV="$WORK/inventory.tsv"
: >"$INVENTORY_TSV"
DECLARE_ONLY=1
GEN_FILE=""
GEN_STREAM_SHA=""
for PROFILE in "${PROFILE_LIST[@]}"; do
  export PROFILE
  run_axes_for_profile
done
unset DECLARE_ONLY

# ---------------------------------------------------------------------
# --allowed-skips expansion: turn each exact-id/trailing-* pattern into
# the exact set of declared cell ids it matches. An exact (non-glob)
# pattern that matches no declared id is a usage error (exit 2) — a
# typo'd or since-renamed cell id must never silently become a no-op
# skip declaration; a glob is allowed to match zero (e.g. a defensive
# "decode/gst-play/*" passed before every profile's decode cells exist
# in a --cells-narrowed run).
# ---------------------------------------------------------------------
ALLOWED_SKIPS_JSON='[]'
if [[ -n "$ALLOWED_SKIPS_ARG" ]]; then
  declared_ids=$(cut -f1 "$INVENTORY_TSV" | sort -u)
  allowed_skip_ids_file="$WORK/allowed-skips.txt"
  : >"$allowed_skip_ids_file"
  IFS=',' read -r -a allowed_skip_patterns <<<"$ALLOWED_SKIPS_ARG"
  for pattern in "${allowed_skip_patterns[@]}"; do
    # Only cell-id characters plus one optional trailing "*" — no other
    # shell/glob metacharacters ("?", "[...]", etc). The old
    # `^[^*]+\*?$` check let those through unnoticed: bash's `case`
    # pattern matching below still treats "?" and "[...]" as globs, so
    # an "exact" (non-"*"-terminated) entry like "udp/?s-to-tsp" could
    # silently match more than the one declared id it appears to name.
    if [[ ! "$pattern" =~ ^[A-Za-z0-9._/-]+\*?$ ]]; then
      echo "run-matrix: --allowed-skips entry '$pattern' is malformed — each entry must be an exact cell id or an id prefix ending in a single trailing '*', using only letters, digits, '.', '_', '/', '-' (no shell/glob metacharacters such as '?' or '[...]')" >&2
      exit 2
    fi
    is_glob=0
    [[ "$pattern" == *'*' ]] && is_glob=1
    matched_any=0
    while IFS= read -r id; do
      [[ -z "$id" ]] && continue
      case "$id" in
        $pattern)
          printf '%s\n' "$id" >>"$allowed_skip_ids_file"
          matched_any=1
          ;;
      esac
    done <<<"$declared_ids"
    if [[ $is_glob -eq 0 && $matched_any -eq 0 ]]; then
      echo "run-matrix: FATAL: --allowed-skips entry '$pattern' is not a declared cell id" >&2
      exit 2
    fi
  done
  ALLOWED_SKIPS_JSON=$(sort -u "$allowed_skip_ids_file" | jq -R . | jq -s .)
fi

# A subset pattern that matches no declared cell is a typo or a vanished
# cell family, never an empty selection. Under a --cells narrowing a
# pattern may legitimately match nothing, so the check needs the default.
if [[ -n "$SUBSET_NAME" && "$CELLS_GLOB" == "*" ]]; then
  dead=$(subset_dead_patterns "$SUBSET_CELLS" "$(cut -f1 "$INVENTORY_TSV" | sort -u)")
  if [[ -n "$dead" ]]; then
    echo "run-matrix: FATAL: [${SUBSET_NAME}_subset] pattern(s) match no declared cell: $(tr '\n' ' ' <<<"$dead")" >&2
    exit 2
  fi
fi

SHAPE=subset
[[ "$CELLS_GLOB" == "*" && "$PROFILES_ARG" == "$ALL_PROFILE_NAMES" && -z "$SUBSET_NAME" ]] && SHAPE=full
jq -n --arg shape "$SHAPE" --arg seconds "$SECONDS_ARG" --arg cells_glob "$CELLS_GLOB" \
  --arg profiles "$PROFILES_ARG" --rawfile tsv "$INVENTORY_TSV" \
  --argjson tools "$(tool_versions_json)" --argjson allowed_skips "$ALLOWED_SKIPS_JSON" \
  --arg arch "$(uname -m)" \
  '{shape: $shape, seconds_per_cell: ($seconds | tonumber), cells_glob: $cells_glob,
    profiles: ($profiles | split(",")),
    cells: ($tsv | split("\n") | map(select(length > 0)) | map(split("\t") | {id: .[0], profile: .[1]})),
    allowed_skips: $allowed_skips, tools: $tools, arch: $arch}' >"$OUTDIR/inventory.json"
declared=$(jq '.cells | length' "$OUTDIR/inventory.json")
echo "run-matrix: declared $declared cell(s), shape=$SHAPE" >&2

# Same per-seconds budget the per-cell shapes use — gen/verify here do
# real work proportional to --seconds (this scales correctly even for a
# very long --seconds, e.g. a soak run), unlike
# REPORT_TIMEOUT's flat floor below (report merge/render's work scales
# with cell *count*, not stream duration).
bootstrap_budget=$(cell_timeout "$SECONDS_ARG")

for PROFILE in "${PROFILE_LIST[@]}"; do
  export PROFILE
  echo "run-matrix: profile=$PROFILE seconds=$SECONDS_ARG cells=$CELLS_GLOB au-sizes=$AU_SIZES" >&2

  GEN_FILE="$WORK/gensrc-$PROFILE.ts"
  timeout --kill-after=5 "${bootstrap_budget}s" \
    "$BIN" gen --profile "$PROFILE" --seconds "$SECONDS_ARG" --out "$GEN_FILE" --au-sizes "$AU_SIZES"
  GEN_VERIFY_JSON="$WORK/gensrc-$PROFILE-verify.json"
  timeout --kill-after=5 "${bootstrap_budget}s" \
    "$BIN" verify --file "$GEN_FILE" --expect "$PROFILE" --seconds "$SECONDS_ARG" --json "$GEN_VERIFY_JSON"
  # Guarded the same way as every per-cell jq read (see
  # run_send_peer_recv's comment) — but unlike a per-cell read, an
  # unparseable $GEN_VERIFY_JSON here is fatal to the WHOLE run (every
  # transparent-tier cell this profile touches needs a real
  # $GEN_STREAM_SHA to compare against), so this fails loudly and exits
  # immediately rather than limping on with every transparent cell
  # reporting a confusing blanket mismatch.
  GEN_STREAM_SHA=$(jq -r '.metrics.stream_sha256' "$GEN_VERIFY_JSON" 2>/dev/null) || GEN_STREAM_SHA=""
  if [[ -z "$GEN_STREAM_SHA" ]]; then
    echo "run-matrix: FATAL: could not read stream_sha256 from $GEN_VERIFY_JSON (unparseable or missing) — cannot proceed" >&2
    exit 2
  fi
  export GEN_FILE GEN_STREAM_SHA

  run_axes_for_profile
done

# ---------------------------------------------------------------------
# Merge + render
# ---------------------------------------------------------------------

echo "run-matrix: merging cell results..." >&2
merge_rc=0
# A reused --outdir from a prior failed run may still hold that run's
# results.json; without this, a merge that fails below would leave the
# stale file in place for the render guard's `[[ -s results.json ]]`
# check (and any caller reading it) to find and mistake for this run's
# output.
rm -f "$OUTDIR/results.json"
timeout --kill-after=5 "${REPORT_TIMEOUT}s" \
  "$BIN" report merge \
  --cells-dir "$CELLS_DIR" \
  --expectations "$SCRIPT_DIR/expectations.toml" \
  --meta "$OUTDIR/meta.json" \
  --inventory "$OUTDIR/inventory.json" \
  --out "$OUTDIR/results.json" || merge_rc=$?

# Only render if merge actually wrote results.json — merge (see above)
# writes nothing on any exit-2 error (usage/IO/parse/inventory
# mismatch), so a bare, unguarded render call here would itself fail
# reading a nonexistent file and, under this script's `set -e`, abort
# BEFORE the "(exit $merge_rc)" echo/exit below ever runs, masking the
# documented merge_rc-carries-the-exit-code contract with whatever
# unrelated exit code render's own IO error happened to use.
if [[ -s "$OUTDIR/results.json" ]]; then
  timeout --kill-after=5 "${REPORT_TIMEOUT}s" \
    "$BIN" report render --in "$OUTDIR/results.json" --out "$OUTDIR/results.md"
fi

# Truthful either way: results.json only exists here if merge wrote it
# (and, per the guard above, render then succeeded on it too — a render
# failure would have aborted the script before this line under `set
# -e`), so a failed merge (no file) is reported as such instead of
# unconditionally claiming both files were written.
if [[ -s "$OUTDIR/results.json" ]]; then
  echo "run-matrix: wrote $OUTDIR/results.json + $OUTDIR/results.md (exit $merge_rc)" >&2
  # The shape string comes from the merge, which read the census from
  # expectations.toml; nothing here hard-codes a cell count.
  echo "run-matrix: shape=$(jq -r '.inventory.shape' "$OUTDIR/results.json")" \
    "expected_full_cells=$(jq -r '.inventory.expected_full_cells' "$OUTDIR/results.json")" >&2
else
  echo "run-matrix: no results.json written (report merge exit $merge_rc)" >&2
fi
exit "$merge_rc"
