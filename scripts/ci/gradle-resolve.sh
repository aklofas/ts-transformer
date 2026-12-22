#!/usr/bin/env bash
# Fetches everything the JVM build downloads (the Gradle distribution, the
# plugins, and every resolvable configuration through the resolveAll task of
# gradle-resolve-all.init.gradle) in a retried call before the build, so a
# fetch that fails once is retried instead of failing the build minutes
# later, and a failure shows before the build starts. The later Gradle calls
# of the job find it all in the Gradle user home. Any failure of that call is
# retried, a broken build file included: about four minutes more.
# The build asks Maven Central first and Google's mirror of Maven Central
# last (the plugins ask the Plugin Portal first, which answers every plugin
# file of this build with a redirect to Maven Central); every file is checked
# against its SHA-256 in bindings/jvm/gradle/verification-metadata.xml, so the
# mirror is trusted for availability only. On a "not found" Gradle tries the
# next repository itself. On a 429, a 5xx, a reset or a read timeout it fails
# the build without asking the next one, and Maven Central has refused
# runners with 429 through all three attempts, minutes apart. So attempt 2
# runs with TSTRANS_MAVEN_MIRROR_FIRST=1, which puts the mirror first in both
# build files (before the Plugin Portal too), after ANY failed attempt: what
# Gradle prints differs by what was refused (a refused POM or module file
# disables the repository and says so, a refused jar names the status but
# disables nothing, a plugin refused through the Portal's redirect names
# neither), and a failure the order cannot cure (a file missing from both, a
# broken build file) fails the same either way. Attempt 3 goes back to the
# order the step started with, so a Maven Central that has recovered while
# the mirror refuses still gets its chance. When the mirror-first attempt is
# the one that succeeds, the variable goes into $GITHUB_ENV for the job's
# later steps: Gradle keeps what it resolved per repository, so a later call
# with Maven Central first would ask Maven Central again, while with the
# mirror first it finds everything in the Gradle user home and asks nobody
# (all measured with a local proxy, Gradle 9.5.1). After each failed attempt
# the probe below prints what the repository answers a HEAD request from
# this runner.
#
# Usage: gradle-resolve.sh [--no-test] [gradle arguments...] (added to the
# resolveAll call). --no-test leaves out the configurations only the tests use
# (a job that runs no test, such as the jar assembly and the publish).
# Runs from bindings/jvm. Environment: GRADLEW (default ./gradlew, the wrapper
# to call); TSTRANS_MAVEN_MIRROR_FIRST (read by the build files: the order
# the step starts with; 1 = the mirror first); GITHUB_ENV (when set, the file
# the switch is appended to after a mirror-first attempt succeeded).
# Three attempts, 60 s and 180 s apart, each bounded to 180 s when GNU
# timeout is available, plus a probe of at most 3 x 15 s after each failed
# attempt: at most 3 x (190 + 45) + 240 s, about 16 minutes.
set -euo pipefail

here="$(CDPATH='' cd -- "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
props=()
if [ "${1:-}" = --no-test ]; then props=(-PresolveAllNoTest=true); shift; fi
cd "$here/../../bindings/jvm"
waits="60 180"
# A wall-clock bound for one call, when GNU timeout is available (not on
# macOS; Windows' own timeout.exe is a different tool).
bound=()
if timeout --version 2>/dev/null | grep -q GNU; then bound=(timeout -k 10 180); fi

# After a failed attempt: what the repository answers a HEAD request now, for
# the first three URLs Gradle searched ("Searched in the following locations:")
# or was refused ("Could not GET '<url>'"; both Gradle 9.5.1's wording, read
# from its output): the status and the cache and proxy
# headers. It prints and never changes the exit status or the retry. A URL
# that carries userinfo is neither requested nor printed.
# Every line goes through say: only printable ASCII, and `##[` broken up,
# because the runner reads that legacy command form anywhere in a line. A `::`
# command must start its line, and every line starts with "probe: ".
say() { printf '%s\n' "probe: $1" | LC_ALL=C tr -cd '\11\12\40-\176' | sed 's/##\[/# #[/g'; }
probe() { # <the attempt's output>
  local urls u st hdr line h v n=0
  urls="$(awk '/Searched in the following locations:/ {f = 1; next}
    f && /^[[:space:]]*- https?:\/\// {sub(/^[[:space:]]*- /, ""); sub(/[[:space:]]+$/, ""); print; next}
    {f = 0}
    /Could not (GET|HEAD) '"'"'https?:\/\// {u = $0; sub(/.*Could not (GET|HEAD) '"'"'/, "", u); sub(/'"'"'.*/, "", u); print u}' "$1" | awk '!seen[$0]++')"
  if [ -z "$urls" ]; then
    say 'no URL under "Searched in the following locations:" or "Could not GET" in this attempt'"'"'s output'
    return 0
  fi
  if ! command -v curl >/dev/null 2>&1; then
    say "curl is not installed; nothing requested"
    return 0
  fi
  while IFS= read -r u; do
    case "${u#*://}" in */*) h="${u#*://}"; h="${h%%/*}" ;; *) h="${u#*://}" ;; esac
    case "$h" in *@*) say "a URL with credentials was not requested"; continue ;; esac
    [ "$n" -lt 3 ] || break
    n=$((n + 1))
    st=0
    hdr="$(curl -sS -I --max-time 15 "$u" 2>&1)" || st=$?
    if [ "$st" -ne 0 ]; then
      say "$u -> no answer (curl exit $st)"
      continue
    fi
    hdr="$(printf '%s\n' "$hdr" | tr -d '\r')"
    line="$u -> $(printf '%s\n' "$hdr" | awk 'NR == 1 {print $2}')"
    for h in age cf-cache-status cf-ray retry-after x-cache x-served-by server; do
      # awk reads to the end: an early exit would fail the pipe under pipefail.
      v="$(printf '%s\n' "$hdr" | awk -v k="$h" '!f && tolower($0) ~ "^" k ":" {f = 1; sub(/^[^:]*:[[:space:]]*/, ""); print}')"
      [ -z "$v" ] || line="$line $h=$v"
    done
    say "$line"
  done <<<"$urls"
}

out="$(mktemp)"
trap 'rm -f "$out"' EXIT
# The order the step started with: attempts 1 and 3 run with it.
start_order="${TSTRANS_MAVEN_MIRROR_FIRST:-}"
attempt=1
while :; do
  # The init script path is relative: Gradle on Windows gets no MSYS path.
  # The output is shown and kept for the probe; Gradle's status decides, not tee's.
  set +e
  ${bound[@]+"${bound[@]}"} "${GRADLEW:-./gradlew}" --no-daemon --init-script ../../scripts/ci/gradle-resolve-all.init.gradle resolveAll \
      ${props[@]+"${props[@]}"} "$@" 2>&1 | tee "$out"
  rc=${PIPESTATUS[0]}
  set -e
  if [ "$rc" -eq 0 ]; then
    if [ "${TSTRANS_MAVEN_MIRROR_FIRST:-}" = 1 ] && [ "$start_order" != 1 ] && [ -n "${GITHUB_ENV:-}" ]; then
      echo "TSTRANS_MAVEN_MIRROR_FIRST=1" >> "$GITHUB_ENV"
      echo "gradle-resolve.sh: the mirror-first attempt succeeded; the job's later Gradle calls ask the mirror first too (TSTRANS_MAVEN_MIRROR_FIRST=1 in GITHUB_ENV)"
    fi
    exit 0
  fi
  echo "::notice::Gradle attempt $attempt of 3 failed with status $rc"
  echo "::group::gradle-resolve: what the repository answered (attempt $attempt)"
  (probe "$out") || say "failed; ignored"
  echo "::endgroup::"
  [ "$attempt" -lt 3 ] || { echo "gradle-resolve.sh: dependency resolution failed 3 times" >&2; exit 1; }
  w="$(echo "$waits" | awk -v i="$attempt" '{print $i}')"
  [ -z "$w" ] || sleep "$w"
  attempt=$((attempt + 1))
  if [ "$attempt" = 2 ]; then
    export TSTRANS_MAVEN_MIRROR_FIRST=1
    echo "gradle-resolve.sh: attempt 2 of 3 asks Google's mirror of Maven Central first (TSTRANS_MAVEN_MIRROR_FIRST=1)"
  else
    if [ -n "$start_order" ]; then export TSTRANS_MAVEN_MIRROR_FIRST="$start_order"; else unset TSTRANS_MAVEN_MIRROR_FIRST; fi
    echo "gradle-resolve.sh: attempt 3 of 3 goes back to the order the step started with"
  fi
done
