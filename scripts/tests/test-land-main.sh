#!/usr/bin/env bash
# Test scripts/land-main.sh (the release gate before main moves) against a throwaway origin.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
land="$here/../land-main.sh"
gate="$here/../perf-gate.py"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/land-main-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
git init -q --bare -b main "$tmp/origin.git"
repo="$tmp/repo"; git clone -q "$tmp/origin.git" "$repo" 2>/dev/null; cd "$repo"
git config user.email t@example.invalid && git config user.name t
mkdir -p crates/a/src docs/internal
printf '[workspace]\nmembers = ["crates/a"]\n\n[workspace.package]\nversion = "0.3.9"\n' > Cargo.toml
echo 1 > crates/a/src/lib.rs
printf '# Perf-gate overrides\n\n- earlier line\n' > docs/internal/perf-gate-overrides.md
echo /target > .gitignore
git add -A && git commit -q -m main && git push -q origin HEAD:main
main_sha=$(git rev-parse HEAD)
export MAST_PERF_GATE_REPO="$repo" MAST_PERF_GATE_FETCH_CMD="env HOME=$tmp/host sh -s"
unset MAST_PERF_GATE_DIR MAST_PERF_GATE_OVERRIDES_FILE MAST_LAND_REMOTE
fails=0
expect() { # expect <exit> <label> cmd...
  local want=$1 label=$2; shift 2
  out=$("$@" 2>&1); got=$?
  if [ "$got" != "$want" ]; then echo "FAIL: $label (exit $got, want $want): $out"; fails=$((fails+1)); else echo "ok: $label"; fi
}
has() { case "$out" in *"$1"*) ;; *) echo "FAIL: output lacks '$1': $out"; fails=$((fails+1)) ;; esac; }
origin_main() { git --git-dir="$tmp/origin.git" rev-parse main; }
runs=10
stamp() { # stamp <commit> <base>: a passing release-test stamp written on the "desktop" slot b (each newer)
  local d="$tmp/host/Work/mast-wt-build-b/target/perf-gate"; mkdir -p "$d"; runs=$((runs + 1))
  printf '{"commit":"%s","time":"2026-12-04T00:00:%sZ","release_tests":"pass","release_selection":"a (base x)","release_base":"%s","budget_tests":[{"name":"b","result":"pass"}],"host":"Linux"}\n' \
    "$1" "$runs" "$2" > "$d/$1.json"
}

git checkout -q -b feature
echo 2 >> crates/a/src/lib.rs; git commit -qam feature
expect 1 "a candidate without a version bump refuses" "$land" feature --dry-run
has "not greater than main's 0.3.9"
sed -i.bak 's/^version = "0.3.9"/version = "0.3.10"/' Cargo.toml && rm -f Cargo.toml.bak; git commit -qam "bump 0.3.10"
cand=$(git rev-parse HEAD)
expect 1 "a candidate without a stamp refuses" "$land" feature --dry-run
has "no passing release+budget stamp"; has "--skip-perf-gate"
expect 1 "a failing release run refuses" env MAST_PERF_GATE_FETCH_CMD="sh -c 'exit 0'" "$land" feature --dry-run
stamp "$cand" "$cand"
expect 1 "a stamp whose run did not diff against main refuses" "$land" feature --dry-run
has "not in main"
stamp "$cand" "$main_sha"
expect 1 "--no-fetch does not see the slot stamp" "$land" feature --no-fetch --dry-run
expect 0 "a newer fetched stamp replaces the local one and passes the dry run" "$land" feature --dry-run
has "would run: git push origin $cand:refs/heads/main"; has "0.3.9 -> 0.3.10"
[ "$(origin_main)" = "$main_sha" ] && echo "ok: a dry run pushes nothing" || { echo "FAIL: dry run moved main"; fails=$((fails+1)); }
expect 0 "a passing candidate lands" "$land" feature
[ "$(origin_main)" = "$cand" ] && echo "ok: origin main is the candidate" || { echo "FAIL: origin main $(origin_main) != $cand"; fails=$((fails+1)); }
expect 1 "landing main again refuses" "$land" feature --dry-run
has "already main"

# Not a fast-forward: a branch cut before the land above.
git checkout -q -b stale "$main_sha"
sed -i.bak 's/^version = "0.3.9"/version = "0.3.11"/' Cargo.toml && rm -f Cargo.toml.bak; git commit -qam "stale bump"
stamp "$(git rev-parse HEAD)" "$main_sha"
expect 1 "a candidate that is not a fast-forward refuses" "$land" stale --dry-run
has "not a fast-forward"

# Override: an extra commit on top of the candidate that only appends the log line.
git checkout -q -b next feature
echo 3 >> crates/a/src/lib.rs; sed -i.bak 's/^version = "0.3.10"/version = "0.3.11"/' Cargo.toml && rm -f Cargo.toml.bak
git commit -qam "next release"
next=$(git rev-parse HEAD)
expect 2 "an override needs a reason" "$land" next --skip-perf-gate "  "
expect 0 "an override lands with a recorded reason" "$land" next --skip-perf-gate "desktop down, David OK"
has "perf gate SKIPPED"
landed=$(origin_main)
[ "$(git rev-parse "$landed^")" = "$next" ] && echo "ok: the override commit's parent is the candidate" || { echo "FAIL: override parent"; fails=$((fails+1)); }
[ "$(git diff --name-only "$next" "$landed")" = docs/internal/perf-gate-overrides.md ] && echo "ok: the override commit only touches the log" || { echo "FAIL: override commit touched $(git diff --name-only "$next" "$landed")"; fails=$((fails+1)); }
log=$(git show "$landed:docs/internal/perf-gate-overrides.md")
case "$log" in *"- earlier line"*"$next land-main: desktop down, David OK"*) echo "ok: the log keeps earlier lines and names the candidate" ;;
  *) echo "FAIL: override log: $log"; fails=$((fails+1)) ;; esac
[ -z "$(git status --porcelain)" ] && echo "ok: the override leaves the checkout untouched" || { echo "FAIL: checkout changed: $(git status --porcelain)"; fails=$((fails+1)); }

# A merge commit that only folds the changelog and bumps the version on top of a stamped head.
git checkout -q -b merged "$(origin_main)"
echo 4 >> crates/a/src/lib.rs; git commit -qam "release 0.3.12 code"
head4=$(git rev-parse HEAD)
stamp "$head4" "$(origin_main)"
git checkout -q -b bump "$head4"
echo "## [0.3.12]" > CHANGELOG.md; git add CHANGELOG.md
sed -i.bak 's/^version = "0.3.11"/version = "0.3.12"/' Cargo.toml && rm -f Cargo.toml.bak; git commit -qam "fold and bump"
git checkout -q merged
echo 5 >> docs/internal/notes.md; git add docs/internal/notes.md; git commit -qm "docs after the run"
git merge -q --no-ff -m "Merge the 0.3.12 bump" bump
expect 0 "a merge commit that only bumps the version and changelog on a stamped head passes" "$land" merged --dry-run
has "version bump"
echo 6 >> crates/a/src/lib.rs; git commit -qam "code after the merge"
expect 1 "a code change after that merge refuses" "$land" merged --dry-run
has "stale"
expect 2 "a whitespace-only override reason is a usage error" "$land" merged --skip-perf-gate "   "
expect 2 "an empty override reason is a usage error" "$land" merged --skip-perf-gate ""

expect 2 "an unknown candidate is a usage error" "$land" no-such-ref --dry-run
expect 2 "no candidate is a usage error" "$land"

[ "$fails" = 0 ] && echo "land-main tests passed" || { echo "$fails land-main test(s) failed"; exit 1; }
