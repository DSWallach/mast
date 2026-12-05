#!/usr/bin/env bash
# Land a release on main: fast-forward main to a candidate only after the release gate passes.
#
#   scripts/land-main.sh <candidate> [--skip-perf-gate "<reason>"] [--no-fetch] [--dry-run]
#
# Checks, in order (each failure refuses the land, exit 1):
#   1. the candidate is a fast-forward of <remote>/main (freshly fetched) and not main itself;
#   2. it is a release: [workspace.package] version in Cargo.toml is greater than main's;
#   3. the perf gate's release part: a stamp from scripts/run_release_tests.sh with passing release
#      and budget tests, for the candidate or for an ancestor followed only by docs/tests/CHANGELOG
#      changes or the version bump, whose run diffed against a commit already in main
#      (scripts/perf-gate.py check --release-only --main). Unless --no-fetch, stamps are first copied
#      from the desktop build slots (scripts/perf-gate.py fetch <host>).
# Then `git push <remote> <candidate>:refs/heads/main` (a plain push, so a main that moved since the
# fetch is refused by the remote, never overwritten).
#
# --skip-perf-gate "<reason>" skips check 3 only. The pushed commit is then a child of the candidate
# whose only change appends "- <time> <candidate> land-main: <reason>" to
# docs/internal/perf-gate-overrides.md, so every override is in main's history.
# --dry-run runs every check and prints the push instead of making it.
# Environment: MAST_LAND_REMOTE (default origin), MAST_PERF_GATE_HOST (default desktop),
# MAST_PERF_GATE_REPO (default: the checkout this script is in).
# Exit: 0 landed (or dry run passed), 1 refused, 2 usage or git error.
set -euo pipefail

usage() { sed -n '2,23p' "$0" >&2; exit 2; }
skip_reason=""; skip=0; fetch=1; dry_run=0; candidate=""
while [ $# -gt 0 ]; do
  case "$1" in
    --skip-perf-gate)
      [ $# -ge 2 ] && [ -n "${2// }" ] || { echo "--skip-perf-gate needs a reason" >&2; exit 2; }
      skip=1; skip_reason=$2; shift ;;
    --no-fetch) fetch=0 ;;
    --dry-run) dry_run=1 ;;
    -h|--help) usage ;;
    -*) echo "unknown option: $1" >&2; usage ;;
    *) [ -z "$candidate" ] || usage; candidate=$1 ;;
  esac
  shift
done
[ -n "$candidate" ] || usage

here="$(cd "$(dirname "$0")" && pwd)"
gate="$here/perf-gate.py"
cd "${MAST_PERF_GATE_REPO:-$here/..}"
remote="${MAST_LAND_REMOTE:-origin}"
host="${MAST_PERF_GATE_HOST:-desktop}"
refuse() { echo "land-main: REFUSED: $*" >&2; exit 1; }

git fetch -q "$remote" "+refs/heads/main:refs/remotes/$remote/main" || { echo "land-main: cannot fetch $remote main" >&2; exit 2; }
main_sha="$(git rev-parse --verify "refs/remotes/$remote/main^{commit}")"
cand="$(git rev-parse --verify --quiet "$candidate^{commit}")" || { echo "land-main: $candidate is not a commit" >&2; exit 2; }

# 1. Fast-forward only.
[ "$cand" != "$main_sha" ] || refuse "$candidate is already main (${main_sha:0:9})"
git merge-base --is-ancestor "$main_sha" "$cand" ||
  refuse "${cand:0:9} is not a fast-forward of $remote/main ${main_sha:0:9}; merge main into the branch and re-run the release tests"

# 2. Every merge to main is a release.
version_at() {
  git show "$1:Cargo.toml" 2>/dev/null | python3 -I -c '
import re, sys
section = None
for line in sys.stdin:
    line = line.strip()
    if line.startswith("["):
        section = line
    elif section == "[workspace.package]":
        m = re.match(r"version\s*=\s*\"([^\"]+)\"\s*$", line)
        if m:
            print(m[1]); break'
}
old_version="$(version_at "$main_sha")"; new_version="$(version_at "$cand")"
[ -n "$old_version" ] && [ -n "$new_version" ] || refuse "cannot read [workspace.package] version from Cargo.toml"
python3 -I -c '
import sys
def key(v): return [int(p) if p.isdigit() else p for p in v.replace("-", ".").split(".")]
sys.exit(0 if key(sys.argv[2]) > key(sys.argv[1]) else 1)' "$old_version" "$new_version" ||
  refuse "version $new_version is not greater than main's $old_version; bump it (every merge to main is a release)"
echo "land-main: ${cand:0:9} fast-forwards main ${main_sha:0:9}, version $old_version -> $new_version"

# 3. Release and budget tests.
target="$cand"
if [ "$skip" = 0 ]; then
  if [ "$fetch" = 1 ]; then
    python3 -I "$gate" fetch "$host" || echo "land-main: warning: could not fetch stamps from $host; checking local stamps only" >&2
  fi
  python3 -I "$gate" check --release-only --commit "$cand" --main "$main_sha" ||
    refuse "no passing release+budget stamp for ${cand:0:9}. Run scripts/run_release_tests.sh ${main_sha:0:9} on a desktop slot (scripts/remote-cargo.sh start ... -- scripts/run_release_tests.sh ${main_sha}), or: $0 $candidate --skip-perf-gate \"<reason>\""
else
  log=docs/internal/perf-gate-overrides.md
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/land-main.XXXXXX")"
  trap 'rm -rf "$tmp"' EXIT
  git show "$cand:$log" > "$tmp/overrides.md" 2>/dev/null || : > "$tmp/overrides.md"
  [ -s "$tmp/overrides.md" ] || rm -f "$tmp/overrides.md"
  MAST_PERF_GATE_OVERRIDES_FILE="$tmp/overrides.md" python3 -I "$gate" override --commit "$cand" \
    --reason "land-main: $skip_reason" > /dev/null
  blob="$(git hash-object -w "$tmp/overrides.md")"
  GIT_INDEX_FILE="$tmp/index" git read-tree "$cand"
  GIT_INDEX_FILE="$tmp/index" git update-index --add --cacheinfo "100644,$blob,$log"
  tree="$(GIT_INDEX_FILE="$tmp/index" git write-tree)"
  target="$(git commit-tree "$tree" -p "$cand" -m "Record the perf-gate override for landing ${cand:0:9}" \
    -m "Reason: $skip_reason")"
  echo "land-main: perf gate SKIPPED; override recorded in ${target:0:9} on top of ${cand:0:9}" >&2
fi

if [ "$dry_run" = 1 ]; then
  echo "land-main: dry run ok; would run: git push $remote $target:refs/heads/main"
  exit 0
fi
git push "$remote" "$target:refs/heads/main" || { echo "land-main: push refused (did main move? re-run)" >&2; exit 2; }
git update-ref "refs/remotes/$remote/main" "$target" 2>/dev/null || true
echo "land-main: landed ${target:0:9} on $remote/main (version $new_version)"
