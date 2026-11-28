#!/usr/bin/env bash
# Fetches everything the JVM build downloads (the Gradle distribution, the
# plugins, and every resolvable configuration through the resolveAll task of
# gradle-resolve-all.init.gradle) in a retried call before the build, so a
# fetch that fails once is retried instead of failing the build minutes
# later, and a failure shows before the build starts. The later Gradle calls
# of the job find it all in the Gradle user home. Any failure of that call is
# retried, a broken build file included: about four minutes more.
# The build asks Maven Central first and Google's mirror of Maven Central
# second; every file is checked against its SHA-256 in
# bindings/jvm/gradle/verification-metadata.xml, so the mirror is trusted for
# availability only. On a "not found" Gradle tries the mirror itself. On a
# 429, a 5xx, a reset or a read timeout it disables Maven Central for the rest
# of that build and fails it without asking the mirror, and Maven Central has
# refused runners with 429 through all three attempts, minutes apart. So after
# an attempt that ended with Maven Central disabled, the next attempts run
# with TSTRANS_MAVEN_MIRROR_FIRST=1, which puts the mirror first in both build
# files, and the variable goes into $GITHUB_ENV for the job's later steps:
# Gradle keeps what it resolved per repository, so a later call with Maven
# Central first would ask Maven Central again, while with the mirror first it
# finds everything in the Gradle user home and asks nobody (both measured with
# a local proxy). After each failed attempt the probe below prints what the
# repository answers a HEAD request from this runner.
#
# Usage: gradle-resolve.sh [--no-test] [gradle arguments...] (added to the
# resolveAll call). --no-test leaves out the configurations only the tests use
# (a job that runs no test, such as the jar assembly and the publish).
# Runs from bindings/jvm. Environment: GRADLEW (default ./gradlew, the wrapper
# to call); TSTRANS_MAVEN_MIRROR_FIRST (read by the build files; set by this
# script as above); GITHUB_ENV (when set, the file the switch is written to).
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
# or was refused ("Could not GET '<url>'"): the status and the cache and proxy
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
      v="$(printf '%s\n' "$hdr" | awk -v k="$h" 'tolower($0) ~ "^" k ":" {sub(/^[^:]*:[[:space:]]*/, ""); print; exit}')"
      [ -z "$v" ] || line="$line $h=$v"
    done
    say "$line"
  done <<<"$urls"
}

out="$(mktemp)"
trap 'rm -f "$out"' EXIT
attempt=1
while :; do
  # The init script path is relative: Gradle on Windows gets no MSYS path.
  # The output is shown and kept for the probe; Gradle's status decides, not tee's.
  set +e
  ${bound[@]+"${bound[@]}"} "${GRADLEW:-./gradlew}" --no-daemon --init-script ../../scripts/ci/gradle-resolve-all.init.gradle resolveAll \
      ${props[@]+"${props[@]}"} "$@" 2>&1 | tee "$out"
  rc=${PIPESTATUS[0]}
  set -e
  [ "$rc" -ne 0 ] || exit 0
  echo "::notice::Gradle attempt $attempt of 3 failed with status $rc"
  echo "::group::gradle-resolve: what the repository answered (attempt $attempt)"
  (probe "$out") || say "failed; ignored"
  echo "::endgroup::"
  [ "$attempt" -lt 3 ] || { echo "gradle-resolve.sh: dependency resolution failed 3 times" >&2; exit 1; }
  # MavenRepo is Gradle's name for mavenCentral(); a "not found" disables nothing.
  if [ "${TSTRANS_MAVEN_MIRROR_FIRST:-}" != 1 ] && grep -q 'Repository MavenRepo is disabled' "$out"; then
    export TSTRANS_MAVEN_MIRROR_FIRST=1
    [ -z "${GITHUB_ENV:-}" ] || echo "TSTRANS_MAVEN_MIRROR_FIRST=1" >> "$GITHUB_ENV"
    echo "::notice::Maven Central refused this runner: the next attempts and the job's later Gradle calls ask Google's mirror of Maven Central first"
  fi
  w="$(echo "$waits" | awk -v i="$attempt" '{print $i}')"
  [ -z "$w" ] || sleep "$w"
  attempt=$((attempt + 1))
done
