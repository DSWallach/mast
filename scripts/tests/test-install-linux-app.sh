#!/usr/bin/env bash
# Test the release gate in scripts/install-linux-app.sh (refuse, pass, --commit, override) with a
# scratch HOME and a throwaway stamp repository.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
install="$here/../install-linux-app.sh"
gate="$here/../perf-gate.py"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/install-linux-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
repo="$tmp/repo"; mkdir -p "$repo" && cd "$repo"
git init -q -b main . && git config user.email t@example.invalid && git config user.name t
echo /target > .gitignore; echo 1 > a.txt; git add -A && git commit -q -m one
first=$(git rev-parse HEAD)
echo 2 > a.txt; git commit -qam two
export MAST_PERF_GATE_REPO="$repo" MAST_PERF_GATE_OVERRIDES_FILE="$tmp/overrides.md" \
  HOME="$tmp/home" XDG_DATA_HOME="$tmp/home/.local/share"
unset MAST_PERF_GATE_DIR
printf '#!/bin/sh\necho mast\n' > "$tmp/mast"; chmod +x "$tmp/mast"
fails=0
expect() { # expect <exit> <label> cmd...
  local want=$1 label=$2; shift 2
  out=$("$@" 2>&1); got=$?
  if [ "$got" != "$want" ]; then echo "FAIL: $label (exit $got, want $want): $out"; fails=$((fails+1)); else echo "ok: $label"; fi
}
has() { case "$out" in *"$1"*) ;; *) echo "FAIL: output lacks '$1': $out"; fails=$((fails+1)) ;; esac; }
installed() { [ -x "$HOME/.local/bin/mast" ]; }
pass='{"result":"pass","selection":"all (base x)","base":"","budget_tests":[{"name":"b","result":"pass"}]}'

expect 1 "install without a release stamp refuses" "$install" "$tmp/mast"
has "refused by the release gate"; has "perf-gate.py fetch desktop"
installed && { echo "FAIL: a refused install copied the binary"; fails=$((fails+1)); } || echo "ok: a refused install copies nothing"
git checkout -q "$first"
python3 -I "$gate" write --section release_tests --json "$pass" >/dev/null
git checkout -q main
expect 1 "a stamp for another commit with source changes since refuses" "$install" "$tmp/mast"
has "stale"
expect 0 "--commit names the commit the binary was built from" "$install" "$tmp/mast" --commit "$first"
installed && echo "ok: the binary is installed" || { echo "FAIL: binary not installed"; fails=$((fails+1)); }
rm -rf "$HOME"
python3 -I "$gate" write --section release_tests --json "$pass" >/dev/null
expect 0 "a release stamp for HEAD passes without a soak" "$install" "$tmp/mast"
has "release and budget tests"
rm -rf "$HOME"
rm -rf "$repo/target"
expect 2 "an override needs a reason" "$install" "$tmp/mast" --skip-perf-gate " "
expect 0 "an override installs and is logged" "$install" "$tmp/mast" --skip-perf-gate "hotfix, David OK"
grep -q "$(git rev-parse HEAD) linux install: hotfix, David OK" "$tmp/overrides.md" && echo "ok: the override is logged" || { echo "FAIL: override log: $(cat "$tmp/overrides.md")"; fails=$((fails+1)); }
expect 2 "an unknown option is refused" "$install" "$tmp/mast" --force

[ "$fails" = 0 ] && echo "install-linux-app tests passed" || { echo "$fails install-linux-app test(s) failed"; exit 1; }
