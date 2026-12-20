#!/usr/bin/env bash
# Shared helpers for the transport-axis interop orchestrator
# (run-matrix.sh). Meant to be SOURCED, not executed.
#
# Validated on linux-x86_64; linux-aarch64 is expected to work for the
# orchestration itself (no arch-specific code: pure bash + the tools it
# shells out to) but hasn't been validated yet, and separately depends
# on whichever peer tools (ffmpeg/tsp/gst-launch-1.0/vlc/cvlc) are
# available as aarch64 apt/deb packages on a given box — they're
# discovered at runtime via `have()` rather than assumed, so a missing
# one degrades to a SKIPPED cell rather than a hard failure, but that's
# a per-tool availability question this directory doesn't track. The
# shell itself is not made macOS-portable (bash arrays, `mapfile`-style
# idioms, and GNU `timeout --kill-after` are all fair game; see
# scripts/check/**'s opposite convention — this directory is
# intentionally NOT part of that rail sweep). No bare `sleep N` as a
# standalone statement inside a loop (the sandbox blocks that shape);
# the short fixed settle sleeps below are one-shot, not loop bodies.
#
# NOT sourced with `set -e` baked in on purpose: the whole point of this
# file's callers is to keep going after one cell's peer command fails.
# Every external command a caller cares about the exit code of must use
# the `cmd || rc=$?` form (never a bare `cmd` on its own line followed by
# reading `$?`) so a failure doesn't blow up the calling script instead.
set -uo pipefail

# ---------------------------------------------------------------------
# Tool discovery
# ---------------------------------------------------------------------

have() { command -v "$1" >/dev/null 2>&1; }

# First line of `$1 $2`'s output (every peer tool below prints its
# version banner on line 1, to stdout or stderr depending on the tool).
_tool_version_line() {
  "$1" "$2" 2>&1 | head -1
}

# JSON object of {tool: "version string"} for every peer tool this
# matrix knows about that's actually installed on this box. A missing
# tool is simply an absent key (not a null value) — keeps the --meta
# blob small and lets a reader tell "not installed" apart from "we
# failed to read its version" at a glance.
tool_versions_json() {
  local json='{}'
  local spec name flag v
  for spec in ffmpeg:-version tsp:--version gst-launch-1.0:--version vlc:--version mpv:--version mediamtx:--version google-chrome:--version chromium:--version; do
    name=${spec%%:*}
    flag=${spec##*:}
    if have "$name"; then
      v=$(_tool_version_line "$name" "$flag")
      json=$(jq --arg k "$name" --arg v "$v" '. + {($k): $v}' <<<"$json")
    fi
  done
  printf '%s' "$json"
}

# The headless browser the whep/* cells drive: Google Chrome where it is
# installed under its own name (the ubuntu-latest runner image and the
# dev box), else Chromium. Echoes the binary name; fails when neither is
# on PATH, which the cells report as SKIPPED_TOOL_MISSING locally (never
# on the runner: interop.yml asserts zero skips).
whep_browser() {
  if have google-chrome; then
    echo google-chrome
  elif have chromium; then
    echo chromium
  else
    return 1
  fi
}

# ---------------------------------------------------------------------
# Port allocation
# ---------------------------------------------------------------------

# Ask the OS for an unused loopback port via a throwaway bind.
#
#   free_port          # UDP namespace (default): srt, rist, udp, rtp cells
#   free_port tcp      # TCP namespace: rtsp-serve, tcp, hls cells
#
# PROBE THE PROTOCOL THE CELL WILL ACTUALLY BIND. The kernel tracks UDP
# and TCP ports in SEPARATE namespaces, so a port free for one is not
# evidence it is free for the other (the same warning
# bindings/python/tests/_builders/ports.py carries). Probing UDP for a
# TCP bind is not a race — it is asking the wrong question, and it is
# what made rtsp-serve/ffmpeg-pull fail with "RtspServer::start: bind
# address in use" while an unrelated TCP socket held the port.
# crates/tst-interop/tests/net_serve.rs already draws this distinction with
# its own `free_tcp_port()`; this is the shell orchestrator catching up.
#
# The residual same-protocol TOCTOU between this probe's close and the
# real bind is the accepted trade-off crates/tst-interop/tests/net_loopback.rs
# documents; deliberately NOT papered over with a retry loop, which would
# mask genuine bind failures.
free_port() {
  local proto=${1:-udp}
  local sock_type
  case "$proto" in
    udp) sock_type=SOCK_DGRAM ;;
    tcp) sock_type=SOCK_STREAM ;;
    *) echo "free_port: unknown protocol '$proto' (want tcp or udp)" >&2; return 2 ;;
  esac
  python3 -c "import socket; s=socket.socket(socket.AF_INET, socket.$sock_type); s.bind((\"127.0.0.1\", 0)); print(s.getsockname()[1]); s.close()"
}

# reserve_port <transport> <out-var> — set <out-var> to one port no other
# reservation in the caller's USED_PORTS table holds, and record it there.
# Re-probes while the candidate is already taken by an earlier
# reservation: those sockets may not have bound yet, so the kernel can hand
# the same free port out twice. The caller declares `USED_PORTS` as an
# associative array (bash >= 4).
#
# Call it directly, never as `$(reserve_port …)`: a command substitution
# runs in a subshell, whose write to USED_PORTS dies with it, and every
# reservation would then be checked against an empty table. `printf -v`
# hands the port back without one.
#
# With DRY_RUN_PORT_NEXT set (stress.sh --dry-run), the port comes from
# that counter instead of the kernel: nothing binds, and the counter
# advances in the caller's shell only, so a reservation made in a subshell
# hands the same port out again and the dry run's per-step table shows it.
reserve_port() {
  local transport=$1 out=$2 port=""
  until [[ -n "$port" && -z "${USED_PORTS[$port]:-}" ]]; do
    if [[ -n "${DRY_RUN_PORT_NEXT:-}" ]]; then
      port=$DRY_RUN_PORT_NEXT
      DRY_RUN_PORT_NEXT=$((port + 1))
    elif [[ "$transport" == "tcp" ]]; then
      port=$(free_port tcp)
    else
      port=$(free_port udp)
    fi
  done
  USED_PORTS[$port]=1
  printf -v "$out" '%s' "$port"
}

# ---------------------------------------------------------------------
# Cell-id <-> filesystem-safe name
# ---------------------------------------------------------------------

# Cell ids use `/` (e.g. "srt/us-to-ffmpeg"); filenames can't. One
# escape for every log/work/cell-json filename this orchestrator writes.
slug() {
  printf '%s' "${1//\//_}"
}

# ---------------------------------------------------------------------
# Cell selection (--cells GLOB)
# ---------------------------------------------------------------------

# True iff cell id "$1" matches the orchestrator's --cells glob
# (default "*", i.e. everything) and, under --only-subset, one of the
# subset's patterns in SUBSET_CELLS (one per line). Plain bash `case`
# globs — the same `*`/`?`/`[...]` shapes run-matrix.sh's own --help
# documents.
cell_selected() {
  case "$1" in
    $CELLS_GLOB) ;;
    *) return 1 ;;
  esac
  [[ -n "${SUBSET_CELLS:-}" ]] || return 0
  local p
  while IFS= read -r p; do
    case "$1" in
      $p) return 0 ;;
    esac
  done <<<"$SUBSET_CELLS"
  return 1
}

# subset_dead_patterns <patterns> <declared ids>
#
# Each subset pattern (one per line) that matches none of the declared
# cell ids (one per line), one per line: a misspelt or vanished family
# would otherwise silently select nothing.
subset_dead_patterns() {
  local p id hit
  while IFS= read -r p; do
    [[ -n "$p" ]] || continue
    hit=0
    while IFS= read -r id; do
      case "$id" in
        $p) hit=1; break ;;
      esac
    done <<<"$2"
    [[ $hit -eq 1 ]] || echo "$p"
  done <<<"$1"
}

# subset_cells <expectations.toml> <name>
#
# The cell patterns of the file's `[<name>_subset]` table, one per line:
# a `cells = [` line, one quoted pattern per line (trailing comma
# optional), then `]`. Fails, printing nothing usable, on a missing,
# unterminated or empty table or an unquoted pattern — the same shapes
# `report merge`'s expectations parser (report/matrix.rs
# `parse_expectations_file`) refuses.
subset_cells() {
  awk -v hdr="[$2_subset]" '
    { line = $0; gsub(/^[[:space:]]+|[[:space:]]+$/, "", line) }
    line == "" || line ~ /^#/ { next }
    state == 0 && line == hdr { state = 1; next }
    state == 0 { next }
    state == 1 {
      if (line ~ /^cells[[:space:]]*=[[:space:]]*\[$/) { state = 2; next }
      bad = 1; exit
    }
    state == 2 && line == "]" { state = 3; exit }
    state == 2 {
      sub(/,$/, "", line)
      if (line !~ /^"[^"]+"$/) { bad = 1; exit }
      print substr(line, 2, length(line) - 2); n++
    }
    END { if (bad || state != 3 || n == 0) exit 1 }' "$1"
}

# ---------------------------------------------------------------------
# Timeout budgets
# ---------------------------------------------------------------------

# Wall-clock multiplier + flat floor applied to a cell's --seconds
# duration to get the `timeout` budget for ONE side of a cell (our
# process or the peer's): generous enough to absorb connection setup
# (SRT/RIST handshake, DNS-free loopback TCP connect) without being so
# loose that a genuinely wedged peer stalls the whole matrix for
# minutes. See `serve_timeout` for the HLS/RTSP-serve variant, which
# additionally has to outlive the driver's own 10s post-push LINGER
# (crates/tst-interop/src/serve.rs's `LINGER` const).
CELL_TIMEOUT_MULTIPLIER=3
CELL_TIMEOUT_FLOOR=15
# Extra margin added on top of `cell_timeout` for the side of a cell
# that binds/serves (HLS/RTSP `send --url hls://...` / `rtsp://...`):
# covers the driver's own LINGER (10s) plus mux/HTTP-server setup slop.
SERVE_LINGER_MARGIN=20

# `$1` = --seconds value for this cell (a plain non-negative integer —
# run-matrix.sh's own --seconds parsing enforces that, see its --help).
# Two defensive details, both load-bearing even though today's one
# caller (run-matrix.sh's own --seconds flag) already validates its
# input before this ever runs:
# - The explicit digits-only guard turns a malformed/empty `$1` into a
#   clear message instead of a cryptic `$(( ))` syntax error, and stops
#   it here rather than propagating an empty/garbage timeout budget to
#   every `timeout` call this script makes.
# - The `10#` base-10 prefix on the arithmetic itself is REQUIRED even
#   after the digits-only guard passes: bash's arithmetic evaluator
#   treats a leading-zero literal as octal, and "08"/"09" aren't valid
#   octal digits — `$(( 08 * 3 + 15 ))` fails with "value too large for
#   base" despite `08` passing a plain `^[0-9]+$` check. `10#08` forces
#   base-10 interpretation regardless of leading zeros.
cell_timeout() {
  [[ "$1" =~ ^[0-9]+$ ]] || {
    echo "cell_timeout: expected a non-negative integer, got: ${1:-<empty>}" >&2
    return 1
  }
  echo $(( 10#$1 * CELL_TIMEOUT_MULTIPLIER + CELL_TIMEOUT_FLOOR ))
}

serve_timeout() {
  echo $(( $(cell_timeout "$1") + SERVE_LINGER_MARGIN ))
}

# Budget for operations that aren't tied to a cell's --seconds duration at
# all (the bootstrap `gen`/`verify` of the per-profile source file, and the
# final `report merge`/`report render`) but still must never hang the whole
# matrix unattended (CI and soak runs require bounded setup, and malformed
# third-party input must fail promptly). Every
# one of these operates on data that can arrive
# malformed from a third-party remuxer (`verify`) or, for `report
# merge`/`render`, on N small already-written JSON files — none of them
# have a legitimate reason to run long, so one generous flat floor covers
# all of them rather than scaling a multiplier that doesn't apply.
REPORT_TIMEOUT=120

# ---------------------------------------------------------------------
# Format axis: profile registry + per-tool analyzer/decode helpers
# ---------------------------------------------------------------------
#
# The 12 canonical profile names, in crates/tst-interop/src/profiles.rs's
# registry order — hardcoded here since this script has no Rust-
# introspection path (registry-shape drift is caught by that file's own
# `registry_has_twelve_unique_named_profiles` test, not by this list).
ALL_PROFILE_NAMES="baseline,klv-sync,misp,h265-klv,av1-klv-a,av1-klv-b,h266-klv,audio,two-program,pcr-tight,pcr-sparse,pts-rollover"

# Expected total `ffprobe -show_streams` stream count for `$1` (a profile
# name): one video + one KLV PID per program, +1 more if the profile
# carries an audio stream — mirrors profiles.rs's `programs`/`audio`
# fields (only `two-program` sets programs=2; only `audio` sets
# audio=true; every other profile is 1 program, no audio, hence the `*`
# fallback). Deliberately NOT a `codec_type` assertion: ffmpeg's mpegts
# demuxer classifies our AV1 carriage's PMT stream_type 0x06 as generic
# `"data"`, not `"video"` (verified: `av1-klv-a`/`av1-klv-b` both show
# `["data","data"]` via `ffprobe -show_streams -of json` even though PID
# *count* is correct) — a known, already-documented AV1-in-TS carriage
# gap (see README), not something this structural probe should paper
# over by asserting a codec_type it can't get right.
expected_stream_count() {
  case "$1" in
    two-program) echo 4 ;;
    audio) echo 3 ;;
    *) echo 2 ;;
  esac
}

# tsanalyze_ts_line_counters_zero <tsanalyze --normalized output>
#
# Extracts the `invalidsyncs`/`transporterrors`/`suspectignored` fields
# from the single `ts:`-prefixed summary line `tsanalyze --normalized`
# emits (verified stable across all 12 profiles' synthetic fixtures —
# see README) and echoes a human-readable verdict line: "0" (clean) or
# a nonzero-counters/unparseable message. Caller checks the echoed text
# for the literal string "0" alone vs anything else.
#
# Then every `pid:` line's `pcrleap`, `ptsleap` and `discontinuities`
# must be 0. TSDuck counts a leap when a PID's PCR (or PTS) moves
# backward or forward by more than one second from the previous value,
# and a discontinuity at each continuity-counter break: all three are 0
# on a conforming, lossless, locally generated stream, so a muxer PCR or
# PTS step-back fails the cell from an analyzer that is not ours. The
# one exception is a clock that wraps at its modulus inside the capture
# (as the pts-rollover profile does; see _tsanalyze_wrapped): TSDuck
# counts the wrap itself as one backward leap, so one leap on that clock
# is excused, and a second still fails. The first offending PID is
# echoed with its raw counters.
tsanalyze_ts_line_counters_zero() {
  local out="$1"
  local tsline invalidsyncs transporterrors suspectignored
  tsline=$(grep -m1 '^ts:' <<<"$out") || tsline=""
  invalidsyncs=$(grep -oE 'invalidsyncs=[0-9]+' <<<"$tsline" | cut -d= -f2) || invalidsyncs=""
  transporterrors=$(grep -oE 'transporterrors=[0-9]+' <<<"$tsline" | cut -d= -f2) || transporterrors=""
  suspectignored=$(grep -oE 'suspectignored=[0-9]+' <<<"$tsline" | cut -d= -f2) || suspectignored=""
  if [[ -z "$invalidsyncs" || -z "$transporterrors" || -z "$suspectignored" ]]; then
    echo "could not parse ts: line counters from --normalized output (got: ${tsline:-<no ts: line found>})"
    return
  fi
  if [[ "$invalidsyncs" -ne 0 || "$transporterrors" -ne 0 || "$suspectignored" -ne 0 ]]; then
    echo "nonzero counters: invalidsyncs=$invalidsyncs transporterrors=$transporterrors suspectignored=$suspectignored"
    return
  fi
  local pidlines line pid pcrleap ptsleap disc
  pidlines=$(grep '^pid:' <<<"$out") || pidlines=""
  if [[ -z "$pidlines" ]]; then
    echo "could not parse pid counters"
    return
  fi
  while IFS= read -r line; do
    pid=$(_tsanalyze_field pid "$line")
    pcrleap=$(_tsanalyze_field pcrleap "$line")
    ptsleap=$(_tsanalyze_field ptsleap "$line")
    disc=$(_tsanalyze_field discontinuities "$line")
    if [[ -z "$pid" || -z "$pcrleap" || -z "$ptsleap" || -z "$disc" ]]; then
      echo "could not parse pid counters"
      return
    fi
    if (( pcrleap - $(_tsanalyze_wrapped pcr "$line") > 0 || ptsleap - $(_tsanalyze_wrapped pts "$line") > 0 \
          || disc != 0 )); then
      echo "nonzero pid counters: pid=$pid pcrleap=$pcrleap ptsleap=$ptsleap discontinuities=$disc"
      return
    fi
  done <<<"$pidlines"
  echo "0"
}

# _tsanalyze_field <name> <normalized line>: the integer value of the
# `:<name>=` field, or nothing.
_tsanalyze_field() {
  grep -oE "(^|:)$1=[0-9]+" <<<"$2" | head -1 | cut -d= -f2 || true
}

# _tsanalyze_wrapped <pcr|pts> <pid: line>: 1 when the clock wrapped at
# its modulus inside the capture, else 0. A real wrap starts within one
# hour of clock below the modulus (2^33 at 90 kHz for PTS, 2^33 x 300 at
# 27 MHz for PCR) and ends within one hour above zero. An hour is longer
# than any matrix capture yet far closer to the modulus than a timeline
# reset lands, so a backward reset that ends below its start (from 33 s
# to 1 s, say) is not taken for a wrap.
_tsanalyze_wrapped() {
  local first last modulus bound
  first=$(_tsanalyze_field "first$1" "$2")
  last=$(_tsanalyze_field "last$1" "$2")
  if [[ "$1" == pcr ]]; then
    modulus=2576980377600 bound=97200000000
  else
    modulus=8589934592 bound=324000000
  fi
  if [[ -n "$first" && -n "$last" ]] && (( first >= modulus - bound && last <= bound )); then
    echo 1
  else
    echo 0
  fi
}

# publish_generation <k> <log> -- <cmd...>
#
# One publisher generation of the soak's rtsp-publish legs: runs <cmd...>
# (a gst-launch-1.0 pipeline under `timeout`) in the background with its
# output in <log>, then copies <log> to stdout. PUBLISH_GEN_PID holds the
# child's pid while it runs, so the caller's TERM trap can kill it at once.
# Returns the generation's exit status, except that status 1 (gst-launch-1.0's
# own error exit) after the pipeline logged `Got EOS` is a send failure while
# closing a stream whose media was already delivered (rtspclientsink's final
# message hitting a closed connection): it is logged and counted as a clean
# end, provided the log's first `ERROR:` line comes after `Got EOS`. An error
# before EOS fails the generation; which error follows EOS is not matched (the
# wording is GStreamer's, and a different message there is not told apart from
# the send failure), because the receiver's generation count judges whether the
# media arrived. Any other nonzero status still fails, EOS or not: a timeout
# kill (124 or 137) means the generation overran, and a signal death or a
# crash is not a send failure.
publish_generation() {
  local k=$1 log=$2 rc=0 last
  shift 2
  [[ "${1:-}" == "--" ]] && shift
  "$@" >"$log" 2>&1 &
  PUBLISH_GEN_PID=$!
  wait "$PUBLISH_GEN_PID" || rc=$?
  PUBLISH_GEN_PID=""
  cat "$log"
  echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) publisher: generation $k ended rc=$rc"
  if [[ "$rc" -eq 1 ]] && awk '/Got EOS/ && !eos { eos = NR } /ERROR:/ && !err { err = NR }
      END { exit !(eos && (!err || err > eos)) }' "$log"; then
    last=$(grep -v '^[[:space:]]*$' "$log" | tail -1)
    echo "generation $k: post-EOS send failure ($last), counted as a clean end"
    rc=0
  fi
  return "$rc"
}

# tsp_analyze_counters_zero <tsp -P analyze combined output>
#
# Same idea for `tsp -P analyze`'s "TRANSPORT STREAM ANALYSIS REPORT"
# header block, which carries the same three global counters under
# different, human-formatted labels ("With invalid sync: .... N"):
# verified stable (same 3 fields, same block position) across all 12
# profiles. NOTE: `tsp -P analyze`'s report freely uses the bare word
# "error" as a static field LABEL ("With transport error: .... 0")
# regardless of the counter's value — the generic marker-grep this
# script uses elsewhere would false-positive on every clean run, which
# is why this cell extracts the actual numeric counters instead of
# grepping for error-shaped words (see run_analyze_tsp's caller).
tsp_analyze_counters_zero() {
  local out="$1"
  local invalid_sync transport_error suspect_ignored
  invalid_sync=$(grep -oE 'With invalid sync: *\.+ *[0-9]+' <<<"$out" | grep -oE '[0-9]+$') || invalid_sync=""
  transport_error=$(grep -oE 'With transport error: *\.+ *[0-9]+' <<<"$out" | grep -oE '[0-9]+$') || transport_error=""
  suspect_ignored=$(grep -oE 'Suspect and ignored: *\.+ *[0-9]+' <<<"$out" | grep -oE '[0-9]+$') || suspect_ignored=""
  if [[ -z "$invalid_sync" || -z "$transport_error" || -z "$suspect_ignored" ]]; then
    echo "could not parse tsp analyze counters (invalid_sync=${invalid_sync:-?} transport_error=${transport_error:-?} suspect_ignored=${suspect_ignored:-?})"
    return
  fi
  if [[ "$invalid_sync" -ne 0 || "$transport_error" -ne 0 || "$suspect_ignored" -ne 0 ]]; then
    echo "nonzero counters: invalid_sync=$invalid_sync transport_error=$transport_error suspect_ignored=$suspect_ignored"
    return
  fi
  echo "0"
}

# ---------------------------------------------------------------------
# decode/* cells: exclusion filters (verified, not guessed)
# ---------------------------------------------------------------------
#
# `decode/{ffplay,vlc,mpv,gst-play}/<profile>` cells are
# CONTAINER-ACCEPTANCE probes: pass iff the player opens the file and no
# container/TS/PSI-level error
# appears — NOT a full-decode assertion. `crates/tst-interop/src/fixtures.rs`'s
# H.264/H.265/H.266/AV1/AAC generators only build real, decodable data on
# keyframes; every inter-frame AU is filler bytes wrapped in a bare
# NAL/OBU/frame header by design (see README's rtsp-serve/vlc-probe
# finding for the original instance of this). Every player this script
# drives therefore logs a stream of codec-payload decode complaints on
# EVERY profile it can open at all — verified line-for-line against real
# captured logs (all 12 profiles x ffplay/vlc/mpv, and all 12
# profiles x gst-play) before being added here, not guessed:
#   - h264: "crop values invalid", "sps_id N out of range",
#     "non-existing PPS/SPS N referenced", "decode_slice_header error",
#     "no frame!", "Error decoding the extradata"
#   - h265/h266 (vvc): "PPS id N not available"/"PPS id out of range",
#     "vps_video_parameter_set_id out of range", "Failed to read unit N
#     (type N)", "Failed to parse picture unit", "Error parsing NAL
#     unit #N"
#   - aac: "Reserved bit set", "Number of bands (N) exceeds limit (N)",
#     "Scalefactor (N) out of range", "channel element N is not
#     allocated", "Error decoding audio."
#   - mpv-specific decode-loop phrasing (only surfaces once mpv's own
#     `--vo=null` genuinely selects+decodes a track, unlike its old
#     `--no-video` invocation — see MPV_NO_STREAMS_SELECTED below):
#     "Error while decoding frame!"
#   - gst-play-specific phrasings for the same filler-AU mechanism
#     (playbin instantiates the decoder/parser, the payload yields zero
#     frames, the element reports it at EOS): "No valid frames decoded
#     before end of stream" (gstvideodecoder via avdec_h264 — 8 of the
#     12 profiles) / "No valid frames found before end of stream"
#     (gstbaseparse via h265parse — h265-klv), each followed by an
#     "ERROR debug information: ..." companion line naming the emitting
#     base-class function (excluded by that function name, the stable
#     anchor across GStreamer builds' differing source paths). The audio
#     profile's AAC filler yields the same "No valid frames decoded
#     before end of stream" through gstaudiodecoder (via avdec_aac),
#     whose companion line names gst_audio_decoder_sink_eventfunc — a
#     different suffix from the video/parse base classes, so it slipped
#     past the anchor above and FAILed decode/gst-play/audio on 3 of 4
#     runs (identical harness, tool versions and runner image on the one
#     PASS — the EOS report is timing-dependent against the headless
#     pulsesink failure, the phrasing is not).
#     av1-klv-*
#     and h266-klv produce NO output at all under --quiet (GStreamer
#     1.24 wires no AV1-in-TS / VVC decode path in playbin, so no
#     decoder ever instantiates to complain) — nothing to exclude.
# None of these indicate a container/PSI-level problem; all are excluded
# from the marker-grep every decode cell applies. Every alternative below
# is anchored to the surrounding fixed text actually observed (not a
# bare, generic word like "is not allocated" or "Scalefactor" alone) so
# this can't swallow an unrelated real error that happens to share a
# word — re-verified against the same captured logs (12 profiles x
# ffplay/vlc/mpv) this was originally built from: identical PASS/FAIL
# outcome per cell before and after tightening.
DECODE_PAYLOAD_NOISE='crop values invalid|sps_id [0-9]+ out of range|non-existing (PPS|SPS) [0-9]+ referenced|decode_slice_header error|no frame!|vps_video_parameter_set_id out of range|Failed to read unit [0-9]+ \(type [0-9]+\)|Failed to parse picture unit|PPS id [0-9]+ not available|PPS id out of range|Error parsing NAL unit #[0-9]+|Error decoding the extradata|Reserved bit set|Number of bands \([0-9]+\) exceeds limit \([0-9]+\)|Scalefactor \([-0-9]+\) out of range|channel element [0-9.]+ is not allocated|Error decoding audio\.|Error while decoding frame!|No valid frames (decoded|found) before end of stream|debug information: .*gst_((video_decoder|base_parse)_sink_event_default|audio_decoder_sink_eventfunc)'

# gst-play-specific: headless-sandbox audio-sink setup noise, observed
# only on the `audio` profile (the sole fixture with an audio track, so
# the only cell where playbin builds an audio sink): ALSA userspace
# config probing fails without a sound card ("ALSA lib conf.c:...:
# ... returned error" and friends), OpenAL's PipeWire backend can't
# create an event context, and pulsesink's connect is refused — none of
# it says anything about the INPUT FILE. Anchored on the ALSA-lib
# source-file prefix / the exact observed sink lines so a real
# container error can't be swallowed. Decode cells are local-file
# probes with no transport, so "Connection refused" here can only be
# the audio server. Verified against the same 12-profile
# gst-play capture as the DECODE_PAYLOAD_NOISE additions above.
GST_PLAY_ENV_NOISE='^ALSA lib (conf|confmisc|pcm)\.c:[0-9]+:|Failed to create PipeWire event context|Failed to connect: Connection refused'

# ffplay-specific: `-nodisp` in this headless sandbox (no $DISPLAY, no
# real video output device) makes ffplay print "Failed to open file '...'
# or configure filtergraph" at exit REGARDLESS of whether the input was
# ever a valid, fully-decodable stream — verified with a control file
# (plain `ffmpeg -f lavfi testsrc ... -c:v libx264` H.264 file, zero
# relation to this crate's code): ffplay prints the exact same line on
# it. SDL/headless-display noise, not a signal about the input file.
FFPLAY_ENV_NOISE="Failed to open file .* or configure filtergraph"

# vlc-specific: reuses run_serve_peer_probe's already-established,
# already-verified sandbox-startup exclusion list (PulseAudio/D-Bus/
# $DISPLAY-less headless noise — see that function's doc comment).
VLC_ENV_NOISE='vlcpulse audio output error|dbus interface error|globalhotkeys|no suitable interface module|main libvlc error: interface'

# mpv-specific, NOT a text exclusion: mpv's invocation is
# `--vo=null --frames=10 --ao=null <file>` — deliberately `--vo=null`
# (discard rendered video frames), NOT `--no-video` (an earlier version
# of this cell used `--no-video`, which disables video TRACK SELECTION
# outright, not just display — on every profile but `audio`, this
# crate's synthetic fixtures carry no audio track either, so mpv ended
# up with literally nothing to select and validated NOTHING about the
# file at all; switched to `--vo=null` specifically to make this a
# genuine container-acceptance probe). With `--vo=null`, mpv genuinely
# selects and attempts to decode the video track — this codebase's
# H.264/H.265 filler content decodes with the same "Error while
# decoding frame!" noise `DECODE_PAYLOAD_NOISE` already excludes, so
# `baseline`-shaped profiles now PASS this cell. Two profile classes
# still hit "No video or audio streams selected." even with genuine
# track selection enabled, for their own real, verified reasons: `av1`
# profiles (this codebase's AV1 carriage, PMT stream_type 0x06, is
# never classified as a video track by mpv's ffmpeg-based demuxer, same
# root cause as the AV1-in-TS gap documented elsewhere) and `h266-klv`
# (mpv identifies the VVC video track but "Failed to initialize a
# decoder for codec 'vvc'" — this box's mpv build has no working VVC
# decoder at all, a distinct finding from ffmpeg's own vps_id=0
# rejection — both are left as unexcluded, real marker matches). Confirmed
# on a plain ffmpeg-authored control file too that "No video or audio
# streams selected." is deterministic given these conditions, not
# input-specific. That phrase does NOT itself match the generic
# error-marker grep (case-insensitively, `\berror\b` doesn't match the
# plural "Errors" in mpv's own trailing "Exiting... (Errors when loading
# file)" line) — so unlike ffplay/vlc, mpv needs an EXPLICIT substring
# check in addition to the marker-grep, or a genuine no-track-selected
# failure would silently read as a clean PASS. See run_decode_probe's
# caller.
MPV_NO_STREAMS_SELECTED="No video or audio streams selected"

# ---------------------------------------------------------------------
# Cell JSON emission (RawCell — see crates/tst-interop/src/report/mod.rs)
# ---------------------------------------------------------------------
#
# Callers set these globals before sourcing this file's emit_* helpers:
#   CELLS_DIR  - directory RawCell JSON files are written into
#   OUTDIR     - the run's top-level --outdir (logs are recorded
#                relative to this, for a portable results.json)
#   PROFILE    - the profile name every cell in the current loop
#                iteration is testing (see run-matrix.sh's per-profile
#                loop)

# emit_cell <id> <peer> <direction> <tier> <verdict> <logfile> \
#           <metrics_json_file|-> [failure_text...]
#
# The one place that actually writes a `$CELLS_DIR/<slug>.json` file.
# `metrics_json_file` is a path to a file holding one JSON CellMetrics
# object (e.g. what `tst-interop send/verify --json FILE` wrote), or the
# literal `-` for `metrics: null` (SKIPPED_TOOL_MISSING, or a FAIL where
# neither side ever produced a parseable capture). Every remaining
# argument is one human-readable failure string.
emit_cell() {
  local id=$1 peer=$2 direction=$3 tier=$4 verdict=$5 logfile=$6 metrics_file=$7
  shift 7
  local failures_json='[]'
  if [[ $# -gt 0 ]]; then
    failures_json=$(printf '%s\n' "$@" | jq -R . | jq -s .)
  fi
  local metrics_json='null'
  if [[ "$metrics_file" != "-" && -s "$metrics_file" ]]; then
    metrics_json=$(cat "$metrics_file")
  fi
  local log_rel=$logfile
  if [[ "$logfile" == "$OUTDIR"/* ]]; then
    log_rel=${logfile#"$OUTDIR"/}
  fi
  local out_file="$CELLS_DIR/$(slug "$id").json"
  jq -n \
    --arg id "$id" --arg profile "$PROFILE" --arg peer "$peer" \
    --arg direction "$direction" --arg tier "$tier" --arg verdict "$verdict" \
    --arg log "$log_rel" --argjson failures "$failures_json" --argjson metrics "$metrics_json" \
    '{id: $id, profile: $profile, peer: $peer, direction: $direction, tier: $tier,
      verdict: $verdict, failures: $failures, metrics: $metrics, log: $log}' \
    >"$out_file"
}

emit_pass() {
  local id=$1 peer=$2 direction=$3 tier=$4 logfile=$5 metrics_file=$6
  emit_cell "$id" "$peer" "$direction" "$tier" PASS "$logfile" "$metrics_file"
}

emit_fail() {
  local id=$1 peer=$2 direction=$3 tier=$4 logfile=$5 metrics_file=$6
  shift 6
  emit_cell "$id" "$peer" "$direction" "$tier" FAIL "$logfile" "$metrics_file" "$@"
}

# metrics_only <verify_report_file> <out_file>
#
# `tst-interop recv|verify --json` both write a VerifyReport
# (`{pass, failures, metrics: {...}}`) — one level of nesting deeper
# than `send --json`'s bare CellMetrics, and deeper than what
# `emit_cell`'s `metrics_file` argument expects (a bare CellMetrics
# object, matching RawCell.metrics's shape in report/mod.rs). Callers that
# only have a VerifyReport file (every `recv`/`verify` call site) must
# route it through this first — passing a VerifyReport straight to
# emit_cell embeds the wrong shape and `report merge` fails to parse
# the cell (missing `video_aus` etc., since it lands one level too
# high).
# Never fails (always returns 0), even if `$1` is missing/truncated/
# malformed JSON — every one of its 4 call sites in run-matrix.sh is a
# bare statement (`metrics_only "$vjson" "$mjson"`), and this function's
# own exit status IS that bare statement's exit status under `set -e`;
# a real-world truncated VerifyReport (e.g. a peer or `verify` process
# killed mid-write by a `timeout --kill-after`) would otherwise abort the
# whole matrix run right here. On failure `$2` ends up empty (the `>`
# redirection still creates/truncates it before jq runs and fails) —
# `emit_cell`'s own `-s "$metrics_file"` check already treats an empty
# file the same as "no metrics" (`metrics: null`), so no caller-side
# fallback is needed beyond never dying.
metrics_only() {
  jq '.metrics' "$1" >"$2" 2>/dev/null || true
}

emit_skipped() {
  local id=$1 peer=$2 direction=$3 tier=$4 reason=$5
  local logfile="$LOGS_DIR/$(slug "$id").log"
  printf 'SKIPPED_TOOL_MISSING: %s\n' "$reason" >"$logfile"
  emit_cell "$id" "$peer" "$direction" "$tier" SKIPPED_TOOL_MISSING "$logfile" - "$reason"
}

# counter_rises <label> <console_file> <within> <through>
#
# Judges a once-a-second counter the browser page prints as
# `<label> <n>` lines (the whep/* cells' `FRAMES` and `AUDIO`): some
# sample among the first <within> must be above 0, and from that sample
# through sample <through> every sample must exceed the one before it.
# Echoes nothing when the counter passes, else one reason line. Samples
# after <through> are not judged: the stream ends about then, and the
# counter stops rising with it.
counter_rises() {
  local label=$1 file=$2 within=$3 through=$4
  awk -v label="$label" -v within="$within" -v through="$through" '
    $1 == label { n++; v[n] = $2 + 0 }
    END {
      if (n < through) {
        printf "%s: only %d sample(s) printed, %d needed\n", label, n, through
        exit
      }
      first = 0
      for (i = 1; i <= within && i <= n; i++) if (v[i] > 0) { first = i; break }
      if (!first) {
        printf "%s: no sample above 0 within the first %d (values:", label, within
        for (i = 1; i <= within && i <= n; i++) printf " %d", v[i]
        printf ")\n"
        exit
      }
      for (i = first + 1; i <= through; i++) if (v[i] <= v[i - 1]) {
        printf "%s: sample %d (%d) does not exceed sample %d (%d)\n", label, i, v[i], i - 1, v[i - 1]
        exit
      }
    }' "$file"
}

# declare_cell <id> — inventory pass (run-matrix.sh sets DECLARE_ONLY=1
# and calls every cell shape once per profile BEFORE executing anything;
# each shape records the id it WOULD run and returns). `report merge
# --inventory` later compares the produced cells against this exact
# multiset.
declare_cell() {
  printf '%s\t%s\n' "$1" "$PROFILE" >>"$INVENTORY_TSV"
}

# ---------------------------------------------------------------------
# Long-run helpers (soak.sh + stress.sh)
# ---------------------------------------------------------------------
#
# Moved out of soak.sh so stress.sh launches and samples its processes
# the same way. Every helper takes its state as arguments; the one
# global is PIDS (record_pid_to writes it), which the CALLER declares
# with `declare -A PIDS`.

# canon_int <value> <max> <flag-name> -> canonical value on stdout.
# Canonicalizes a user-supplied digit string WITHOUT bash arithmetic:
# strips leading zeros as a STRING, then compares by length and
# lexicographically (exact for digit strings of any size). The caller
# has already checked `^[0-9]+$`. See soak.sh's argument parsing for
# the two hazards (octal leading zeros, signed 64-bit wrap) this avoids.
canon_int() {
  local v=$1 max=$2 flag=$3
  v=$(printf '%s' "$v" | sed -E 's/^0+([0-9])/\1/')
  if [[ ${#v} -gt ${#max} ]] || { [[ ${#v} -eq ${#max} ]] && [[ "$v" > "$max" ]]; }; then
    echo "${0##*/}: $flag must be <= $max, got: $1" >&2
    return 2
  fi
  printf '%s' "$v"
}

# event_to <events_log> <text...> — appends "<utc> text" to the
# timestamped lifecycle event log. (soak.sh wraps it as `event <text...>`.)
event_to() {
  local log=$1
  shift
  echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) $*" >>"$log"
}

# record_pid_to <pids_dir> <events_log> <role> <pid> — writes both the
# caller's PIDS[role] entry and the on-disk pidfile `<pids_dir>/<role>.pid`
# (what an operator watching a detached `nohup ... &` run polls, and what
# sample_loop re-reads every tick), then logs LAUNCHED.
#
# The pidfile is written to a dotfile and renamed into place, so a
# sampler tick that races a relaunch (stress.sh's hold restarts a
# receiver under the same role) reads either the old pid or the new one,
# never an empty or half-written file. sample_loop's `*.pid` glob does
# not match the `.<role>.pid.tmp` dotfile (no dotglob).
record_pid_to() {
  local pids_dir=$1 events_log=$2 role=$3 pid=$4
  PIDS[$role]=$pid
  printf '%s\n' "$pid" >"$pids_dir/.$role.pid.tmp" && mv -f "$pids_dir/.$role.pid.tmp" "$pids_dir/$role.pid"
  event_to "$events_log" "LAUNCHED role=$role pid=$pid"
}

# wait_for_bound_addr <stdout_file> <timeout_s> <who> [<key>] -- polls
# (sanctioned `until ...; do sleep N; done` shape — see this file's
# header on why a bare loop+sleep is avoided) for `proxy::run`'s
# `{"listening": "host:port"}` stdout line and echoes the address, or
# exits 1 after <timeout_s> with an error prefixed `<who>:`. <key>
# (default `listening`) names the JSON key: `serving` for `serve-whep`'s
# `{"serving": "http://host:port/mount"}` line.
wait_for_bound_addr() {
  local stdout_file=$1 timeout_s=$2 who=$3 key=${4:-listening} deadline addr
  deadline=$(($(date +%s) + timeout_s))
  addr=""
  until [[ -n "$addr" || $(date +%s) -ge $deadline ]]; do
    if [[ -s "$stdout_file" ]]; then
      addr=$(jq -r --arg key "$key" '.[$key] // empty' "$stdout_file" 2>/dev/null) || addr=""
    fi
    [[ -n "$addr" ]] || sleep 0.2
  done
  if [[ -z "$addr" ]]; then
    echo "$who: no {\"$key\": ...} line within ${timeout_s}s (see $stdout_file)" >&2
    exit 1
  fi
  printf '%s' "$addr"
}

# git_or_null <repo_root> <git args...> -> JSON string or null
git_or_null() {
  local repo_root=$1 out
  shift
  if out=$(cd "$repo_root" && git "$@" 2>/dev/null); then
    jq -Rn --arg v "$out" '$v'
  else
    echo null
  fi
}

# require_built_commit <bin> <repo_root> <who>
#
# Exits 2 unless <bin> says it was built from the commit <repo_root>'s HEAD
# names (`<bin> build-commit`). The run's evidence names that commit, so a
# binary left from another commit, one built without git (`unknown`), or
# one that is missing or does not answer would run a tree the evidence
# does not name. Neither side sees uncommitted changes; provenance.json
# records them.
require_built_commit() {
  local bin=$1 repo_root=$2 who=$3 built head
  if [[ ! -x "$bin" ]]; then
    echo "$who: $bin is missing or not executable: cannot tell which commit it was built from" >&2
    exit 2
  fi
  if ! built=$("$bin" build-commit 2>/dev/null); then
    echo "$who: '$bin build-commit' failed: cannot tell which commit it was built from" >&2
    exit 2
  fi
  if ! head=$(git -C "$repo_root" rev-parse HEAD 2>/dev/null); then
    echo "$who: git -C $repo_root rev-parse HEAD failed: no commit to hold $bin to" >&2
    exit 2
  fi
  if [[ "$built" != "$head" ]]; then
    echo "$who: $bin was built from $built, but $repo_root's HEAD is $head: rebuild it from HEAD" >&2
    exit 2
  fi
}

# write_provenance <repo_root> <out_json> <argv_json> <env_json>
#
# WHAT ran, from WHICH tree, on WHAT host. Recorded, not gated. `git` is
# optional — a tarball checkout records `null`s rather than failing the
# launch. <argv_json> is the caller's own argument vector as a JSON
# array; <env_json> is a JSON object of every env knob that can change
# the run without appearing in argv (each caller declares its own).
# `clk_tck` is what proc.csv's CPU tick columns divide by to become
# seconds (`getconf CLK_TCK`, recorded rather than assumed).
write_provenance() {
  local repo_root=$1 out_json=$2 argv_json=$3 env_json=$4
  local submodules_json git_dirty
  submodules_json=$(
    if (cd "$repo_root" && git submodule status --recursive 2>/dev/null) >/dev/null; then
      (cd "$repo_root" && git submodule status --recursive) \
        | awk '{sha=$1; sub(/^[-+U]/, "", sha); print $2 "\t" sha}' \
        | jq -Rn '[inputs | split("\t") | {key: .[0], value: .[1]}] | from_entries'
    else
      echo null
    fi
  )
  git_dirty=$(if (cd "$repo_root" && git diff --quiet HEAD -- 2>/dev/null); then echo false; else echo true; fi)
  jq -n \
    --arg written_utc "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --argjson head "$(git_or_null "$repo_root" rev-parse HEAD)" \
    --argjson describe "$(git_or_null "$repo_root" describe --tags --always --dirty)" \
    --argjson branch "$(git_or_null "$repo_root" rev-parse --abbrev-ref HEAD)" \
    --argjson dirty "$git_dirty" \
    --argjson submodules "$submodules_json" \
    --arg rustc "$(cd "$repo_root" && rustc -V 2>/dev/null || echo unknown)" \
    --arg cargo "$(cd "$repo_root" && cargo -V 2>/dev/null || echo unknown)" \
    --arg hostname "$(hostname 2>/dev/null || echo unknown)" \
    --arg kernel "$(uname -srm)" \
    --arg arch "$(uname -m)" \
    --argjson cpus "$(nproc)" \
    --argjson mem_total_kb "$(awk '/^MemTotal:/{print $2}' /proc/meminfo)" \
    --argjson clk_tck "$(getconf CLK_TCK)" \
    --argjson argv "$argv_json" \
    --argjson env "$env_json" \
    '{written_utc: $written_utc,
      source: {head: $head, describe: $describe, branch: $branch, dirty: $dirty,
               submodules: $submodules},
      toolchain: {rustc: $rustc, cargo: $cargo},
      host: {hostname: $hostname, kernel: $kernel, arch: $arch, cpus: $cpus,
             mem_total_kb: $mem_total_kb, clk_tck: $clk_tck},
      argv: $argv,
      env: $env}' >"$out_json"
}

# sample_loop <deadline_epoch> <start_epoch> <rss_csv> <proc_csv> <host_csv>
#             <pids_dir> <cadence_s> <exclude_role>...
#
# Sanctioned `until <cond>; do ...; sleep N; done` shape (see this
# file's header) rather than a bare `while true` loop with `sleep` in
# its body. Runs as its own background job for the whole run.
#
# Every tick it RE-READS <pids_dir>/*.pid, so a role restarted under a
# new pid is sampled from the next tick on. role = the pidfile's
# basename without `.pid`; process = the text after its LAST '-', leg =
# the text before it (`srt-send` -> srt/send, `srt-3-send` -> srt-3/send).
# Roles named in <exclude_role>... (the sampler itself, a supervisor)
# are skipped. Rows within a tick follow glob (alphabetical) order;
# `report soak` groups by (leg, process) and does not depend on it.
#
# A missing PID (process already gone) writes an empty rss_kb field,
# which is exactly report/rss.rs's `RssSample` crash signal — never
# fails this loop itself, so one dead process doesn't stop sampling the
# others. Three cases for an empty VmRSS read: /proc/<pid> absent = gone,
# empty row; state Z (a zombie: exited, not yet reaped, has no VmRSS) =
# gone, empty row; otherwise a live pid whose read missed = NO rss.csv row
# for that tick, and when SAMPLE_EVENTS_LOG names a file a
# `SAMPLE-MISS leg=… process=… pid=… tick=…` line goes there.
#
# proc.csv and host.csv are written on the SAME tick with the same
# elapsed_s so the three series join on (elapsed_s, pid). Every field
# is best-effort and empty on failure, same as rss_kb, and nothing here
# may fail the loop: a caller's `set -e` is inherited by this background
# job, so every read is `|| field=""`.
#
# /proc/<pid>/stat: fields 14 (utime) and 15 (stime) are cumulative CPU
# ticks; the comm field (2) can itself contain spaces, so the line is
# split AFTER its closing ')' and the indices below are relative to
# field 3 (utime = 12th, stime = 13th after the paren). fds = entry
# count of /proc/<pid>/fd (own-user processes, always readable here;
# empty if it is not).
#
# Ticks sit on ABSOLUTE slots, start + k x cadence: after a tick the loop
# sleeps until the next slot after "now", so the work of a tick never
# stretches the period, and a tick that overran a slot skips it rather
# than sampling twice. Per pid the loop forks nothing: every /proc read
# is a bash `read`, fds are a glob count, the clock is `printf '%(%s)T'`.
# At hundreds of processes a fork per field made a tick take seconds.
sample_loop() {
  local deadline=$1 start=$2 out=$3 proc_out=$4 host_out=$5 pids_dir=$6 cadence_s=$7
  shift 7
  local -a exclude=("$@")
  local -a entries stat_f
  local pidfile role ex entry leg rest process pid rss_kb elapsed now next
  local pstate utime stime threads fds load_fields mem_avail key val line l1 l5 l15 rt
  printf -v now '%(%s)T' -1
  until [[ $now -ge $deadline ]]; do
    elapsed=$((now - start))
    entries=()
    for pidfile in "$pids_dir"/*.pid; do
      [[ -e "$pidfile" ]] || continue
      role=${pidfile##*/}
      role=${role%.pid}
      for ex in "${exclude[@]}"; do [[ "$role" == "$ex" ]] && continue 2; done
      pid=""
      read -r pid <"$pidfile" 2>/dev/null || [[ -n "$pid" ]] || continue
      entries+=("${role%-*}:${role##*-}:$pid")
    done
    for entry in "${entries[@]}"; do
      leg=${entry%%:*}
      rest=${entry#*:}
      process=${rest%%:*}
      pid=${rest#*:}
      rss_kb=""
      utime=""
      stime=""
      threads=""
      fds=""
      pstate=""
      if [[ -r "/proc/$pid/status" ]]; then
        {
          while IFS=$': \t' read -r key val _; do
            case $key in
              VmRSS) rss_kb=$val ;;
              Threads) threads=$val ;;
            esac
          done <"/proc/$pid/status"
        } 2>/dev/null || true
      fi
      if [[ -r "/proc/$pid/stat" ]]; then
        line=""
        read -r line <"/proc/$pid/stat" 2>/dev/null || line=""
        if [[ "$line" == *") "* ]]; then
          read -ra stat_f <<<"${line##*) }" || stat_f=()
          pstate=${stat_f[0]:-}
          utime=${stat_f[11]:-}
          stime=${stat_f[12]:-}
        fi
      fi
      if [[ -r "/proc/$pid/fd" && -x "/proc/$pid/fd" ]]; then
        set -- "/proc/$pid/fd"/*
        # No match leaves the pattern itself, which is not a symlink
        # (every real entry is, even a socket's dangling one).
        if [[ $# -eq 1 && ! -L "$1" ]]; then fds=0; else fds=$#; fi
      fi
      if [[ -z "$rss_kb" && "$pstate" != Z && -d "/proc/$pid" ]]; then
        if [[ -n "${SAMPLE_EVENTS_LOG:-}" ]]; then
          event_to "$SAMPLE_EVENTS_LOG" "SAMPLE-MISS leg=$leg process=$process pid=$pid tick=$elapsed" || true
        fi
      else
        printf '%s,%s,%s,%s,%s\n' "$elapsed" "$leg" "$process" "$pid" "$rss_kb" >>"$out"
      fi
      printf '%s,%s,%s,%s,%s,%s,%s,%s\n' "$elapsed" "$leg" "$process" "$pid" "$utime" "$stime" "$threads" "$fds" >>"$proc_out"
    done
    # /proc/loadavg: "load1 load5 load15 running/total lastpid".
    load_fields=",,,"
    if read -r l1 l5 l15 rt _ </proc/loadavg 2>/dev/null; then
      load_fields="$l1,$l5,$l15,${rt%%/*}"
    fi
    mem_avail=""
    {
      while IFS=$': \t' read -r key val _; do
        [[ "$key" == MemAvailable ]] && { mem_avail=$val; break; }
      done </proc/meminfo
    } 2>/dev/null || true
    printf '%s,%s,%s\n' "$elapsed" "$load_fields" "$mem_avail" >>"$host_out"
    printf -v now '%(%s)T' -1
    next=$((start + ((now - start) / cadence_s + 1) * cadence_s))
    sleep $((next - now))
    printf -v now '%(%s)T' -1
  done
}
