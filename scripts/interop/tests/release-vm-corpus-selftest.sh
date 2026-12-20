#!/usr/bin/env bash
# Self-test for release-vm-corpus.sh's check that the binary it runs is the
# one it just built: with Cargo's output directory redirected, the phase
# must stop before any stage runs the binary at the fixed path. Also for its
# version stage: an unswept checkout ends the phase before the build. On a
# reused VM: a previous run directory that cannot be moved aside, or a
# capture under a folder the sync never writes, ends the phase before the
# inventory. And the report stage is given the acceptance appendix to write
# and the time the replay ended.
#
# git, cargo, aws and mv are stubs in a throwaway HOME's ~/.cargo/bin, which
# the script puts first on PATH (mv fails when STUB_MV_FAIL is set, and moves
# otherwise); the "binary" is a stub that succeeds and logs its arguments.
# The stub git shows one release tag, v0.1.0, and the checkout declares
# STUB_VERSION.
set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
SCRIPT=$HERE/../release-vm-corpus.sh
SHA=0123456789abcdef0123456789abcdef01234567
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
fail=0

mkdir -p "$WORK/home/.cargo/bin" "$WORK/home/ts-transformer/target/release" "$WORK/elsewhere"
cat >"$WORK/home/.cargo/bin/git" <<STUB
#!/usr/bin/env bash
dir=\$PWD
[[ "\$1" == -C ]] && { dir=\$2; shift 2; }
case "\$*" in
  "rev-parse --show-toplevel") cd "\$dir" && pwd -P ;;
  rev-parse*) echo $SHA ;;
  "tag --list"*) echo v0.1.0 ;;
esac
exit 0
STUB
cat >"$WORK/home/.cargo/bin/cargo" <<'STUB'
#!/usr/bin/env bash
[[ "$1" == metadata ]] && printf '{"target_directory": "%s"}\n' "$STUB_TARGET_DIR"
exit 0
STUB
printf '#!/usr/bin/env bash\nexit 0\n' >"$WORK/home/.cargo/bin/aws"
cat >"$WORK/home/.cargo/bin/mv" <<'STUB'
#!/usr/bin/env bash
[[ -z "${STUB_MV_FAIL:-}" ]] || { echo "mv: cannot move: Permission denied" >&2; exit 1; }
exec /bin/mv "$@"
STUB
cat >"$WORK/home/ts-transformer/target/release/tst-interop" <<STUB
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$WORK/bin.log"
exit 0
STUB
chmod +x "$WORK/home/.cargo/bin/"* "$WORK/home/ts-transformer/target/release/tst-interop"
RUN_DIR=$WORK/home/corpus-run-${SHA:0:12}
CAPTURES=$WORK/home/corpus/captures

# corpus <cargo's target directory> [<workspace version> [<env assignment>]]
#   -> the phase's output, its status in $rc. The script is named by a
#   relative path, as on the VM: it changes directory to the checkout and
#   must still find the files beside it.
corpus() {
  rc=0
  printf '[workspace.package]\nversion = "%s"\n' "${2:-0.2.0}" >"$WORK/home/ts-transformer/Cargo.toml"
  out=$(cd "$HERE/.." && env -u TSTRANS_REPO_DIR -u TSTRANS_CORPUS_DIR -u TSTRANS_CORPUS_BUCKET \
    -u TSTRANS_NOT_A_RELEASE HOME="$WORK/home" STUB_TARGET_DIR="$1" ${3:+"$3"} \
    bash ./release-vm-corpus.sh "$SHA" --no-baseline 2>&1) || rc=$?
}

corpus "$WORK/home/ts-transformer/target"
if [[ $rc -ne 0 || "$out" != *"version rc=0"* || "$out" != *"target-dir rc=0"* || "$out" != *"sweep rc=0"* ||
  "$out" != *"CORPUS-DONE rc=0"* ]]; then
  echo "FAIL: the default target directory must pass the check and run the stages (rc=$rc):"
  echo "$out"
  fail=1
fi

corpus "$WORK/elsewhere"
if [[ $rc -eq 0 || "$out" != *"target-dir rc=1"* || "$out" != *"cargo builds into $WORK/elsewhere"* ||
  "$out" == *"inventory rc="* || "$out" != *"CORPUS-DONE rc=1"* ]]; then
  echo "FAIL: a redirected target directory must end the phase before the inventory (rc=$rc):"
  echo "$out"
  fail=1
fi

# The corpus run is release evidence too: a checkout whose version sweep has
# not happened ends the phase before the build.
corpus "$WORK/home/ts-transformer/target" 0.1.0
if [[ $rc -ne 1 || "$out" != *"newest release tag v0.1.0"* || "$out" != *"version rc=1"* ||
  "$out" == *"build rc="* || "$out" != *"CORPUS-DONE rc=1"* ]]; then
  echo "FAIL: an unswept checkout must end the phase at the version stage (rc=$rc):"
  echo "$out"
  fail=1
fi
corpus "$WORK/home/ts-transformer/target" 0.1.0 TSTRANS_NOT_A_RELEASE=1
if [[ $rc -ne 0 || "$out" != *"skipped (TSTRANS_NOT_A_RELEASE=1)"* || "$out" != *"version rc=0"* ||
  "$out" != *"CORPUS-DONE rc=0"* ]]; then
  echo "FAIL: TSTRANS_NOT_A_RELEASE=1 must skip the version stage and say so (rc=$rc):"
  echo "$out"
  fail=1
fi
dry=$(env -u TSTRANS_NOT_A_RELEASE HOME="$WORK/home" bash "$SCRIPT" "$SHA" --no-baseline --dry-run 2>&1)
if [[ "$dry" != *"git fetch --tags origin"* || "$dry" != *"version: bash "*"release-version-check.sh"* ||
  "$dry" != *"report: "*"--acceptances $RUN_DIR/acceptances.txt --completed-utc "* ]]; then
  echo "FAIL: the dry run must name the tag fetch, the version stage and the report's appendix and time:"
  echo "$dry"
  fail=1
fi

# The report writes the acceptance appendix and dates the row by the time
# the replay stage ended (a UTC time to the second).
rm -f "$WORK/bin.log"
corpus "$WORK/home/ts-transformer/target"
report=$(grep '^corpus report ' "$WORK/bin.log")
if [[ $rc -ne 0 || ! "$report" =~ --acceptances\ $RUN_DIR/acceptances\.txt\ --completed-utc\ [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z ]]; then
  echo "FAIL: the report stage must get --acceptances and --completed-utc (rc=$rc): $report"
  echo "$out"
  fail=1
fi

# A previous run directory is moved aside; one that cannot be ends the
# phase, so this run's files never land among the last run's.
mkdir -p "$RUN_DIR"
corpus "$WORK/home/ts-transformer/target"
if [[ $rc -ne 0 || "$out" != *"previous run dir moved to $RUN_DIR-prev-"* || "$out" != *"inventory rc=0"* ]]; then
  echo "FAIL: an existing run directory must be moved aside before the inventory (rc=$rc):"
  echo "$out"
  fail=1
fi
mkdir -p "$RUN_DIR"
corpus "$WORK/home/ts-transformer/target" 0.2.0 STUB_MV_FAIL=1
if [[ $rc -eq 0 || "$out" != *"cannot move the previous run dir $RUN_DIR aside"* ||
  "$out" == *"inventory rc="* || "$out" == *"previous run dir moved"* || "$out" != *"CORPUS-DONE rc=1"* ]]; then
  echo "FAIL: a run directory that cannot be moved aside must end the phase before the inventory (rc=$rc):"
  echo "$out"
  fail=1
fi
rm -rf "$RUN_DIR"
# A run path that is a plain file is moved aside as well.
rm -rf "$RUN_DIR"-prev-*
touch "$RUN_DIR"
corpus "$WORK/home/ts-transformer/target"
if [[ $rc -ne 0 || "$out" != *"previous run dir moved to $RUN_DIR-prev-"* || "$out" != *"inventory rc=0"* ]]; then
  echo "FAIL: a run path that is a plain file must be moved aside before the inventory (rc=$rc):"
  echo "$out"
  fail=1
fi
rm -rf "$RUN_DIR" "$RUN_DIR"-prev-*

# The sync writes captures only outside annotations/, baselines/ and
# quarantine/; a .ts there is a leftover of a reused VM the sweep would count.
mkdir -p "$CAPTURES/annotations" "$CAPTURES/quarantine/x"
touch "$CAPTURES/annotations/a.ts" "$CAPTURES/quarantine/x/b.ts" "$CAPTURES/kept.ts"
corpus "$WORK/home/ts-transformer/target"
if [[ $rc -eq 0 || "$out" != *"2 capture(s) under captures/annotations, captures/baselines or captures/quarantine"* ||
  "$out" != *"unsynced-captures rc=1"* || "$out" == *"inventory rc="* || "$out" != *"CORPUS-DONE rc=1"* ]]; then
  echo "FAIL: a capture under a folder the sync never writes must end the phase before the inventory (rc=$rc):"
  echo "$out"
  fail=1
fi
rm -rf "$CAPTURES"
# One leftover is enough, under any of the three.
for sub in annotations baselines quarantine; do
  mkdir -p "$CAPTURES/$sub"
  touch "$CAPTURES/$sub/one.ts" "$CAPTURES/kept.ts"
  corpus "$WORK/home/ts-transformer/target"
  if [[ $rc -eq 0 || "$out" != *"1 capture(s) under captures/annotations, captures/baselines or captures/quarantine"* ||
    "$out" != *"unsynced-captures rc=1"* || "$out" == *"inventory rc="* || "$out" != *"CORPUS-DONE rc=1"* ]]; then
    echo "FAIL: one capture under captures/$sub must end the phase before the inventory (rc=$rc):"
    echo "$out"
    fail=1
  fi
  rm -rf "$CAPTURES"
done

[[ $fail -eq 0 ]] && echo "release-vm-corpus-selftest: ok"
exit "$fail"
