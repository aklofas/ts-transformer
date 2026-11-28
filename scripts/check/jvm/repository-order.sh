#!/usr/bin/env bash
# The JVM build's repository order, read from Gradle itself. By default the
# plugins ask the Plugin Portal, Maven Central, then Google's mirror of Maven
# Central, and the project asks Maven Central, then the mirror; with
# TSTRANS_MAVEN_MIRROR_FIRST=1 both ask the mirror first. The CI resolve step
# (scripts/ci/gradle-resolve.sh) relies on that switch after a failed attempt,
# so a build file that drops one of its sites, or misspells the variable,
# fails here instead of at the next refusal.
#
# Gradle runs --offline with a throwaway init script that prints the order of
# each repository list (the task is `help`), once with the variable unset and
# once with it set: no network, but the wrapper's distribution and the
# build's plugins must already be in the Gradle user home (the resolve step
# puts them there, and CI runs this rail right after it). Without the
# distribution it prints SKIP and exits 0 (CI's step fails on a SKIP); without
# the plugins Gradle fails, and so does the rail.
#
# Run it: bash scripts/check/jvm/repository-order.sh (Linux and macOS).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT/bindings/jvm"
home="${GRADLE_USER_HOME:-$HOME/.gradle}"
ver="$(sed -n 's#^distributionUrl=.*/gradle-\(.*\)-bin\.zip$#\1#p' gradle/wrapper/gradle-wrapper.properties)"
if ! ls -d "$home/wrapper/dists/gradle-$ver-bin"/*/"gradle-$ver" > /dev/null 2>&1; then
  echo "repository-order: SKIP (no Gradle $ver distribution in $home; run scripts/ci/gradle-resolve.sh first)"
  exit 0
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/order.init.gradle" <<'GRADLE'
settingsEvaluated { s ->
    println "repository-order plugins: " + s.pluginManagement.repositories.collect { it.name }.join(', ')
}
allprojects { p ->
    p.afterEvaluate {
        println "repository-order project: " + p.repositories.collect { it.name }.join(', ')
    }
}
GRADLE

fail=0
check() { # <switch: "" or 1> <want plugins> <want project>
  local out rc got
  set +e
  if [ -n "$1" ]; then
    out="$(TSTRANS_MAVEN_MIRROR_FIRST="$1" ./gradlew --offline --no-daemon -q --init-script "$tmp/order.init.gradle" help 2>&1)"
  else
    out="$(env -u TSTRANS_MAVEN_MIRROR_FIRST ./gradlew --offline --no-daemon -q --init-script "$tmp/order.init.gradle" help 2>&1)"
  fi
  rc=$?
  set -e
  if [ "$rc" -ne 0 ]; then
    printf '%s\n' "$out"
    echo "FAIL: repository-order: Gradle failed (status $rc) with TSTRANS_MAVEN_MIRROR_FIRST=${1:-unset} (it runs offline: are the build's plugins in $home? scripts/ci/gradle-resolve.sh puts them there)"
    exit 1
  fi
  got="$(printf '%s\n' "$out" | sed -n 's/^repository-order plugins: //p')"
  [ "$got" = "$2" ] || { echo "FAIL: repository-order: with TSTRANS_MAVEN_MIRROR_FIRST=${1:-unset} the plugins ask: $got (want: $2)"; fail=1; }
  got="$(printf '%s\n' "$out" | sed -n 's/^repository-order project: //p')"
  [ "$got" = "$3" ] || { echo "FAIL: repository-order: with TSTRANS_MAVEN_MIRROR_FIRST=${1:-unset} the project asks: $got (want: $3)"; fail=1; }
}
check "" "Gradle Central Plugin Repository, MavenRepo, GoogleMavenCentralMirror" "MavenRepo, GoogleMavenCentralMirror"
check 1 "GoogleMavenCentralMirror, Gradle Central Plugin Repository, MavenRepo" "GoogleMavenCentralMirror, MavenRepo"
[ "$fail" = 0 ] || exit 1
echo "repository-order: OK (the mirror is last by default and first with TSTRANS_MAVEN_MIRROR_FIRST=1)"
