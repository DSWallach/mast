#!/usr/bin/env bash
# Unit test for scripts/perf-gate.py (stamp write/check/override) on a throwaway git repo.
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
gate="$here/../perf-gate.py"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/perf-gate-test.XXXXXX")
trap 'rm -r "$tmp"' EXIT
repo="$tmp/repo"; mkdir -p "$repo" && cd "$repo"
git init -q -b main . && git config user.email t@example.invalid && git config user.name t
mkdir -p docs crates/a/src crates/a/tests && echo 1 > docs/a.md && echo 1 > crates/a/src/lib.rs && echo 1 > crates/a/tests/t.rs
git add -A && git commit -q -m base
export MAST_PERF_GATE_REPO="$repo" MAST_PERF_GATE_OVERRIDES_FILE="$tmp/overrides.md"
sha256_of() { if command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1"; else sha256sum "$1"; fi | cut -d' ' -f1; }
printf 'binary' > "$tmp/bin"; digest=$(sha256_of "$tmp/bin")
fails=0
expect() { # expect <0|1|3> <label> cmd...
  local want=$1 label=$2; shift 2
  out=$("$@" 2>&1); got=$?
  if [ "$got" != "$want" ]; then echo "FAIL: $label (exit $got, want $want): $out"; fails=$((fails+1)); else echo "ok: $label"; fi
}
has() { case "$out" in *"$1"*) ;; *) echo "FAIL: output lacks '$1': $out"; fails=$((fails+1)) ;; esac; }
G() { python3 -I "$gate" "$@"; }
tests='{"result":"pass","selection":"x","budget_tests":[{"name":"b","result":"pass"}]}'
soak() { echo "{\"pass\": $1, \"mode\": \"$2\", \"candidate_sha256\": \"$digest\", \"baseline\": {\"cpu_pct\": 1}}"; }

expect 1 "no stamp refuses" G check
has "no stamp for HEAD"
G write --section release_tests --json "$tests" >/dev/null
expect 1 "release tests only refuses" G check
has "no passing soak"
G write --section soak --json "$(soak false real)" >/dev/null
expect 1 "failed soak refuses" G check
G write --section soak --json "$(soak true synthetic)" >/dev/null
expect 1 "synthetic soak refuses" G check
has "needs --real"
G write --section soak --json "$(soak true real)" >/dev/null
expect 0 "full stamp passes" G check
expect 0 "matching binary passes" G check --binary "$tmp/bin"
printf 'other' > "$tmp/other"
expect 1 "different binary refuses" G check --binary "$tmp/other"
has "not the one that was soaked"

stamped=$(git rev-parse HEAD)
echo 2 >> docs/a.md; echo 2 >> crates/a/tests/t.rs; git commit -qam "tests and docs only"
expect 0 "docs/tests-only commit after stamp passes" G check --binary "$tmp/bin"
has "docs/tests only"
# A docs file a crate compiles in (include_str!) is not docs-only: changing it changes the crate.
mkdir -p docs/kit && echo '{}' > docs/kit/example.json
printf 'const K: &str =\n    include_str!("../../../docs/kit/example.json");\n' >> crates/a/src/lib.rs
git add -A && git commit -qm "compile in a docs file"
G write --section release_tests --json "$tests" >/dev/null
G write --section soak --json "$(soak true real)" >/dev/null
expect 0 "stamp at the include commit passes" G check
echo '{"a":1}' > docs/kit/example.json; git commit -qam "edit the compiled-in docs file"
expect 1 "a compiled-in docs change after the stamp refuses" G check
has "docs/kit/example.json"
echo 2 >> crates/a/src/lib.rs; git commit -qam "source change"
expect 1 "source change after stamp refuses" G check
has "stale"; has "crates/a/src/lib.rs"

echo dirty >> crates/a/src/lib.rs
expect 3 "write refuses on a dirty tree" G write --section soak --json "$(soak true real)"
git checkout -q -- .

expect 0 "override records a line" G override --reason "bench host down"
grep -q "$(git rev-parse HEAD) bench host down" "$tmp/overrides.md" && echo "ok: override line has HEAD and reason" || { echo "FAIL: override line"; fails=$((fails+1)); }
expect 2 "override needs a reason" G override --reason "  "

# Overlapping writers: the release-tests and soak sections come from two runs that can overlap.
# Each stamp write must wait for the stamp lock, and neither section may drop the other.
echo 4 >> docs/a.md; git commit -qam "overlap base"
stamp_dir="$repo/target/perf-gate"; stamp="$stamp_dir/$(git rev-parse HEAD).json"
mkdir -p "$stamp_dir"; lock="$stamp_dir/.perf-gate.lock"
python3 -I -c 'import fcntl,os,sys,time
fd = os.open(sys.argv[1], os.O_RDWR | os.O_CREAT)
fcntl.flock(fd, fcntl.LOCK_EX)
print("held", flush=True)
time.sleep(2)' "$lock" > "$tmp/held" 2>&1 &
holder=$!
for _ in $(seq 50); do [ -s "$tmp/held" ] && break; sleep 0.1; done
G write --section soak --json "$(soak true real)" > "$tmp/blocked.out" 2>&1 &
writer=$!
sleep 1
if [ -e "$stamp" ]; then echo "FAIL: a writer did not wait for the stamp lock"; fails=$((fails+1)); else echo "ok: a writer waits for the stamp lock"; fi
wait "$writer"; got=$?
wait "$holder"
[ "$got" = 0 ] && echo "ok: the writer finishes once the lock is free" || { echo "FAIL: writer after lock (exit $got): $(cat "$tmp/blocked.out")"; fails=$((fails+1)); }

rounds_bad=0
for _ in $(seq 20); do
  rm -f "$stamp"
  G write --section release_tests --json "$tests" > /dev/null 2>&1 &
  first=$!
  G write --section soak --json "$(soak true real)" > /dev/null 2>&1 &
  second=$!
  wait "$first"; wait "$second"
  python3 -I -c 'import json, sys
s = json.load(open(sys.argv[1]))
assert s.get("release_tests") == "pass" and s["soak"]["pass"] is True and s["budget_tests"], s' "$stamp" 2>/dev/null || rounds_bad=$((rounds_bad+1))
done
[ "$rounds_bad" = 0 ] && echo "ok: 20 overlapping writer rounds keep both sections" || { echo "FAIL: $rounds_bad of 20 overlapping rounds lost a section"; fails=$((fails+1)); }
G check --binary "$tmp/bin" > /dev/null 2>&1 && echo "ok: stamp from overlapping writers passes the gate" || { echo "FAIL: gate refuses the overlapping-writer stamp"; fails=$((fails+1)); }


# Release-only gate for landing on main and Linux installs (--commit, --release-only, --main),
# the version-bump allowance, and stamps fetched from the desktop build slots.
repo2="$tmp/repo2"; mkdir -p "$repo2" && cd "$repo2"
git init -q -b main . && git config user.email t@example.invalid && git config user.name t
mkdir -p crates/a/src docs
printf '[workspace]\nmembers = ["crates/a"]\n\n[workspace.package]\nversion = "0.3.1"\nedition = "2021"\n' > Cargo.toml
printf '[[package]]\nname = "a"\nversion = "0.3.1"\n\n[[package]]\nname = "dep"\nversion = "1.0.0"\n' > Cargo.lock
printf '[package]\nname = "a"\nversion.workspace = true\n' > crates/a/Cargo.toml
echo 1 > crates/a/src/lib.rs; echo 1 > docs/a.md
git add -A && git commit -q -m main
main_sha=$(git rev-parse HEAD)
git checkout -q -b feature
echo 2 >> crates/a/src/lib.rs; git commit -qam feature
feature_sha=$(git rev-parse HEAD)
export MAST_PERF_GATE_REPO="$repo2"
unset MAST_PERF_GATE_DIR
rel() { echo "{\"result\":\"pass\",\"selection\":\"$1\",\"base\":\"$2\",\"budget_tests\":[{\"name\":\"b\",\"result\":\"pass\"}]}"; }

expect 1 "--commit with no stamp refuses" G check --release-only --commit "$feature_sha" --main "$main_sha"
has "no stamp for ${feature_sha:0:9}"
G write --section release_tests --json "$(rel "a (base main)" "$feature_sha")" >/dev/null
expect 1 "full gate still needs the soak" G check --commit "$feature_sha"
has "no passing soak"
expect 0 "release-only passes without a soak" G check --release-only --commit "$feature_sha"
expect 1 "a run whose base is not in main refuses" G check --release-only --commit "$feature_sha" --main "$main_sha"
has "not in main"
G write --section release_tests --json "$(rel "a (base main)" "$main_sha")" >/dev/null
expect 0 "a run based on main passes the main gate" G check --release-only --commit "$feature_sha" --main "$main_sha"
python3 -I -c 'import json,sys; s=json.load(open(sys.argv[1])); assert s["release_base"]==sys.argv[2] and s["host"], s' \
  "$repo2/target/perf-gate/$feature_sha.json" "$main_sha" && echo "ok: stamp records the base commit and host" || { echo "FAIL: stamp lacks release_base/host"; fails=$((fails+1)); }
G write --section release_tests --json '{"result":"pass","selection":"a (base main)","budget_tests":[{"name":"b"}]}' >/dev/null
expect 1 "a stamp without a base commit refuses the main gate" G check --release-only --commit "$feature_sha" --main "$main_sha"
has "no base commit"
G write --section release_tests --json "$(rel "all (base x)" "")" >/dev/null
expect 0 "a run that selected everything passes the main gate" G check --release-only --commit "$feature_sha" --main "$main_sha"
G write --section release_tests --json "$(rel "a (base main)" "$main_sha")" >/dev/null

# The changelog fold and version bump made after the run keep the stamp.
echo "## 0.3.2" > CHANGELOG.md; git add CHANGELOG.md; git commit -qm "fold changelog"
sed -i.bak 's/^version = "0.3.1"/version = "0.3.2"/' Cargo.toml Cargo.lock && rm -f Cargo.toml.bak Cargo.lock.bak
git commit -qam "bump"
bumped=$(git rev-parse HEAD)
expect 0 "changelog fold and version bump after the stamp pass" G check --release-only --commit "$bumped" --main "$main_sha"
has "version bump"
sed -i.bak 's/^version = "1.0.0"/version = "1.0.1"/' Cargo.lock && rm -f Cargo.lock.bak; git commit -qam "dependency bump"
expect 1 "a dependency version change after the stamp refuses" G check --release-only --main "$main_sha"
has "Cargo.lock"
git reset -q --hard "$bumped"
printf 'publish = false\n' >> crates/a/Cargo.toml; git commit -qam "manifest change"
expect 1 "a non-version manifest change after the stamp refuses" G check --release-only --main "$main_sha"
has "crates/a/Cargo.toml"
git reset -q --hard "$feature_sha"
printf '[workspace.package]\nversion = "0.3.2"\nedition = "2024"\n' > Cargo.toml; git commit -qam "bump and edition"
expect 1 "a bump that also changes another line refuses" G check --release-only --main "$main_sha"
git reset -q --hard "$bumped"

# fetch: stamps from the build host's slot worktrees.
rm -rf "$repo2/target/perf-gate"
host_home="$tmp/host-home"; hostdir="$host_home/Work/mast-wt-build-b/target/perf-gate"; mkdir -p "$hostdir"
printf '{"commit":"%s","time":"2026-12-04T00:00:00Z","release_tests":"pass","release_selection":"a (base x)","release_base":"%s","budget_tests":[{"name":"b"}],"host":"Linux"}\n' \
  "$feature_sha" "$main_sha" > "$hostdir/$feature_sha.json"
echo '{"commit":"nope"}' > "$hostdir/not-a-sha.json"
printf '{"commit":"%s","release_tests":"pass"}\n' "$main_sha" > "$hostdir/$feature_sha.json.bak"
expect 1 "before the fetch the stamp is missing" G check --release-only --commit "$bumped" --main "$main_sha"
export MAST_PERF_GATE_FETCH_CMD="env HOME=$host_home sh -s"
expect 0 "fetch copies slot stamps" G fetch desktop
has "fetched 1 stamp(s) from desktop, 1 new"
expect 0 "a fetched stamp satisfies the main gate" G check --release-only --commit "$bumped" --main "$main_sha"
python3 -I -c 'import json,sys; s=json.load(open(sys.argv[1])); assert "mast-wt-build-b" in s["fetched_from"], s' \
  "$repo2/target/perf-gate/$feature_sha.json" && echo "ok: the fetched stamp names its source" || { echo "FAIL: fetched_from"; fails=$((fails+1)); }
expect 0 "a second fetch changes nothing" G fetch desktop
has "0 new or updated"
rm -rf "$host_home/Work"
expect 0 "fetch from a host without slot stamps is a no-op" G fetch desktop
has "fetched 0 stamp(s)"
export MAST_PERF_GATE_FETCH_CMD="sh -c 'echo down >&2; exit 255'"
expect 2 "a failed fetch exits 2" G fetch desktop
has "down"
unset MAST_PERF_GATE_FETCH_CMD

expect 0 "override names the given commit" G override --commit "$feature_sha" --reason "landing test"
grep -q "$feature_sha landing test" "$tmp/overrides.md" && echo "ok: override --commit line" || { echo "FAIL: override --commit line"; fails=$((fails+1)); }
expect 2 "--commit that is not a commit is a usage error" G check --commit nosuchref
cd "$repo"
export MAST_PERF_GATE_REPO="$repo"

[ -n "$stamped" ] && [ "$fails" = 0 ] && echo "perf-gate tests passed" || { echo "$fails perf-gate test(s) failed"; exit 1; }
