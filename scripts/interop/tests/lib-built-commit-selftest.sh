#!/usr/bin/env bash
# Self-test for lib.sh's require_built_commit: stub binaries against a
# throwaway repository. A soak's evidence names the checkout's HEAD, so the
# binary that runs it must say it was built from that commit; anything else
# (another commit, no stamp, a binary that does not answer or is not there)
# stops the launch with exit 2. Also checks, by text, that soak.sh calls the
# helper right after its build.
set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
LIB=$HERE/../lib.sh
SOAK=$HERE/../soak.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail=0

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
repo=$tmp/repo
mkdir -p "$repo"
git -C "$repo" init -q
git -C "$repo" -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false \
  commit -q --allow-empty -m one
head=$(git -C "$repo" rev-parse HEAD)

# stub <name> <build-commit output> [<exit status>]: a binary that answers
# `build-commit` with the given line and status.
stub() {
  printf '#!/bin/sh\n[ "$1" = build-commit ] || exit 9\necho %s\nexit %s\n' "$2" "${3:-0}" > "$tmp/$1"
  chmod +x "$tmp/$1"
}
stub good "$head"
stub other 0123456789abcdef0123456789abcdef01234567
stub unstamped unknown
stub failing "$head" 3

check() { # <name> <binary> <want rc> <output pattern>
  local name=$1 bin=$2 want=$3 pat=$4
  (
    # shellcheck source=../lib.sh
    source "$LIB"
    require_built_commit "$bin" "$repo" soak
    echo "returned"
  ) > "$tmp/out" 2>&1
  local rc=$?
  if [[ $rc -ne $want ]]; then
    echo "FAIL: $name: exit $rc, wanted $want"; sed 's/^/    /' "$tmp/out"; fail=1; return
  fi
  if ! grep -q -- "$pat" "$tmp/out"; then
    echo "FAIL: $name: output lacks '$pat'"; sed 's/^/    /' "$tmp/out"; fail=1; return
  fi
  # A pass says nothing: the helper returned and printed no complaint.
  if [[ $want -eq 0 && "$(cat "$tmp/out")" != returned ]]; then
    echo "FAIL: $name: the helper printed something"; sed 's/^/    /' "$tmp/out"; fail=1; return
  fi
  echo "ok: $name"
}

check "a binary built from HEAD passes" "$tmp/good" 0 'returned'
check "a binary built from another commit is refused, naming both" "$tmp/other" 2 \
  "soak: $tmp/other was built from 0123456789abcdef0123456789abcdef01234567, but $repo's HEAD is $head"
check "a binary without a stamp is refused" "$tmp/unstamped" 2 \
  "was built from unknown, but $repo's HEAD is $head"
check "a binary whose build-commit fails is refused" "$tmp/failing" 2 \
  "'$tmp/failing build-commit' failed"
check "a missing binary is refused" "$tmp/absent" 2 \
  "$tmp/absent is missing or not executable"
# The whole commit is compared: a stamp that differs from HEAD only in its
# last character, or shares only HEAD's abbreviation, is another commit.
last=${head: -1}
[[ "$last" == 0 ]] && other_last=1 || other_last=0
stub last_differs "${head%?}$other_last"
stub abbreviation_shared "${head:0:7}$(printf '%033d' 0)"
stub abbreviation "${head:0:7}"
check "a binary whose commit differs from HEAD in its last character is refused" \
  "$tmp/last_differs" 2 "was built from ${head%?}$other_last, but $repo's HEAD is $head"
check "a binary whose commit shares only HEAD's first seven characters is refused" \
  "$tmp/abbreviation_shared" 2 "but $repo's HEAD is $head"
check "a binary stamped with HEAD's abbreviation is refused" "$tmp/abbreviation" 2 \
  "was built from ${head:0:7}, but $repo's HEAD is $head"
mv "$repo/.git" "$tmp/git-away"
check "a directory that is not a checkout is refused" "$tmp/good" 2 "rev-parse HEAD failed"
mv "$tmp/git-away" "$repo/.git"

# soak.sh: the first command after the build's `BIN=` line (comments and
# blank lines aside) is the check, before any worker can start.
build_line=$(grep -n '^BIN="\$REPO_ROOT/target/release/tst-interop"$' "$SOAK" | cut -d: -f1)
if [[ -z "$build_line" ]]; then
  echo "FAIL: soak.sh has no BIN= line after its build"; fail=1
else
  next=$(tail -n "+$((build_line + 1))" "$SOAK" | grep -v -e '^[[:space:]]*#' -e '^[[:space:]]*$' | head -1)
  if [[ "$next" == 'require_built_commit "$BIN" "$REPO_ROOT" soak' ]]; then
    echo "ok: soak.sh checks the binary's commit right after its build"
  else
    echo "FAIL: soak.sh's first command after its build is not the commit check: $next"; fail=1
  fi
fi

exit "$fail"
