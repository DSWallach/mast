#!/usr/bin/env bash
# Run the test suites affected by the changes since a base ref.
#
#   scripts/run_release_tests.sh [options] [BASE_REF]
#
# BASE_REF defaults to origin/main. Changed paths
# (BASE_REF...HEAD plus staged and unstaged tracked changes) are mapped to workspace crates, widened
# to every crate that depends on them, and only those suites run:
#   - non-UI crates: cargo nextest, profile `release` (quarantined tests excluded)
#   - mast:         cargo test -p mast --bin mast --test first_run
#   - mast-ui:       cargo test -p mast-ui --lib -- --test-threads=1
# Changes to Cargo.toml, Cargo.lock, rust-toolchain.toml or .config/ select everything.
# Changes that touch no crate (docs, scripts) select no crate suites.
# Every non-dry run checks the preview server protocol and the flow wrapper.
#
# Options:
#   --all               run every suite regardless of the diff
#   --build             also build the installed binary in parallel, in its own target
#                       directory (target/release-build), so it cannot block the tests
#   --quarantine        additionally run the quarantine profile (failures are reported, not fatal)
#   --ui-driver-scenarios  also run the report-only UI driver scenarios
#   --dry-run           print the selection and exit
# The opt-in UI driver scenarios (crates/ui-driver/scenarios/*.yaml) need the platform sandbox
# (sandbox-exec on macOS or Bubblewrap on Linux). They report results without changing the exit status.
# On RESULT: pass (clean tree) it also runs the budget tests and writes the perf-gate stamp
# target/perf-gate/<HEAD>.json (scripts/perf-gate.py), recording BASE_REF's commit. The install
# scripts and scripts/land-main.sh require it; landing on main also needs BASE_REF to be in main.
# On a desktop build slot, start it through scripts/remote-cargo.sh (start ... -- scripts/run_release_tests.sh)
# and copy the stamp back with scripts/perf-gate.py fetch <host>.
#   --timeout SECONDS   wall-clock limit per suite group (default 5400)
#   -h, --help
set -euo pipefail

base_ref="origin/main"
run_all=0; run_build=0; run_quarantine=0; run_scenarios=0; dry_run=0; suite_timeout=5400
while [ $# -gt 0 ]; do
  case "$1" in
    --all) run_all=1 ;;
    --build) run_build=1 ;;
    --quarantine) run_quarantine=1 ;;
    --ui-driver-scenarios) run_scenarios=1 ;;
    --dry-run) dry_run=1 ;;
    --timeout) suite_timeout="$2"; shift ;;
    -h|--help) sed -n '2,/^set /{ /^set /!p; }' "$0"; exit 0 ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) base_ref="$1" ;;
  esac
  shift
done

cd "$(git rev-parse --show-toplevel)"
base_sha="$(git rev-parse --verify --quiet "$base_ref^{commit}")" || { echo "base ref $base_ref is not a commit (git fetch origin?)" >&2; exit 2; }

# Permit a checkout-local nextest installation without changing the user's PATH.
if ! command -v cargo-nextest >/dev/null && [ -x "$PWD/target/test-tools/cargo-nextest" ]; then
  export PATH="$PWD/target/test-tools:$PATH"
fi

# Select packages: prints "all" or a space-separated list of package names.
select_packages() {
  python3 - "$base_sha" <<'PY'
import json, os, subprocess, sys

# Keep both sides of cross-crate renames and count staged and unstaged changes
# independently, even if an unstaged edit reverses a staged change.
changed = set()
for args in ([sys.argv[1] + "...HEAD"], ["--cached", "HEAD"], []):
    paths = subprocess.check_output(
        ["git", "diff", "--name-only", "--no-renames", "-z", *args, "--"]
    )
    changed.update(os.fsdecode(paths).split("\0"))

meta = json.loads(subprocess.check_output(["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"]))
root = meta["workspace_root"] + "/"
members = {p["id"]: p for p in meta["packages"]}
dirs = {}
for p in members.values():
    dirs[p["manifest_path"][len(root):].rsplit("/", 1)[0]] = p["name"]
names = set(dirs.values())
dependents = {n: set() for n in names}
for p in members.values():
    for d in p["dependencies"]:
        if d["name"] in names:
            dependents[d["name"]].add(p["name"])
everything = ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".config/")
hit, wide = set(), False
for f in changed:
    if f in everything[:3] or f.startswith(everything[3]):
        wide = True
        continue
    for d, n in dirs.items():
        if f.startswith(d + "/"):
            hit.add(n)
if wide:
    print("all"); raise SystemExit
stack = list(hit)
while stack:
    for dep in dependents[stack.pop()]:
        if dep not in hit:
            hit.add(dep); stack.append(dep)
print(" ".join(sorted(hit)))
PY
}

with_time_limit() { perl -e 'alarm shift; exec @ARGV' "$suite_timeout" "$@"; }

started=$SECONDS
step_summary=()
run_step() {
  local label="$1" start=$SECONDS result=0
  shift
  printf '\n[%s] %s\n' "$(date -u +%FT%TZ)" "$label"
  "$@" || result=$?
  step_summary+=("$(printf '%6ds  %s (exit %s)' "$((SECONDS - start))" "$label" "$result")")
  return "$result"
}
print_summary() {
  printf '\n== Step timings (%ss total)\n' "$((SECONDS - started))"
  printf '%s\n' "${step_summary[@]}"
}
choose_selection() {
  if [ "$run_all" = 1 ]; then selection="all"; else selection="$(select_packages)"; fi
}

if [ "$dry_run" = 1 ]; then
  choose_selection
else
  trap print_summary EXIT
  run_step "Package selection" choose_selection
fi
echo "base: $base_ref   selection: ${selection:-<none>}"

non_ui_packages=(); run_ui=0; run_mast=0
if [ "$selection" = "all" ]; then
  run_ui=1
  run_mast=1
  while read -r p; do [ "$p" != mast-ui ] && [ "$p" != mast ] && non_ui_packages+=(-p "$p"); done < <(
    cargo metadata --format-version 1 --no-deps --offline | python3 -c 'import json,sys; [print(p["name"]) for p in json.load(sys.stdin)["packages"]]')
else
  for p in $selection; do
    case "$p" in mast-ui) run_ui=1 ;; mast) run_mast=1 ;; *) non_ui_packages+=(-p "$p") ;; esac
  done
fi
echo "nextest packages: ${non_ui_packages[*]:-<none>}   ui suite: $run_ui   mast suite: $run_mast   installed build: $run_build   ui-driver scenarios: $run_scenarios"
[ "$dry_run" = 1 ] && exit 0

status=0; build_pid=""
if [ "$run_build" = 1 ]; then
  ( MAST_USAGE_BUILD_REVISION="$(sh scripts/build-revision.sh)" \
      CARGO_TARGET_DIR="$PWD/target/release-build" cargo build --profile installed -p mast \
      > target/release-build.log 2>&1 ) &
  build_pid=$!
  echo "[$(date -u +%FT%TZ)] installed build started (pid $build_pid, log target/release-build.log)"
fi

run_step "Release selector regression" with_time_limit bash scripts/tests/test-release-selection.sh || status=1
run_step "UI preview server protocol" with_time_limit python3 -B scripts/tests/test-ui-preview-server.py || status=1
run_step "UI flow wrapper" with_time_limit python3 -B scripts/tests/test-ui-flow.py || status=1

compile_and_test() {
  local label="$1"
  shift
  run_step "$label compile" with_time_limit "$@" --no-run &&
    run_step "$label test" with_time_limit "$@"
}
if [ ${#non_ui_packages[@]} -gt 0 ]; then
  command -v cargo-nextest >/dev/null || { echo "cargo-nextest missing: cargo install cargo-nextest --locked" >&2; exit 3; }
  compile_and_test "Nextest release" cargo nextest run --profile release "${non_ui_packages[@]}" || status=1
  if [ "$run_quarantine" = 1 ]; then
    compile_and_test "Nextest quarantine" cargo nextest run --profile quarantine --no-tests=pass "${non_ui_packages[@]}" ||
      echo "quarantine: some tests failed (not fatal)"
  fi
fi
if [ "$run_mast" = 1 ]; then
  compile_and_test "Mast unit and first-run" cargo test -p mast --bin mast --test first_run || status=1
fi
if [ "$run_ui" = 1 ]; then
  if run_step "Mast UI compile" with_time_limit cargo test -p mast-ui --lib --no-run; then
    run_step "Mast UI test" with_time_limit cargo test -p mast-ui --lib -- --test-threads=1 || status=1
  else
    status=1
  fi
  if run_step "UI preview provenance compile" with_time_limit cargo test -p mast-ui --features snapshot --test ui_preview --no-run; then
    run_step "UI preview provenance test" with_time_limit cargo test -p mast-ui --features snapshot --test ui_preview \
      provenance:: -- --test-threads=1 || status=1
  else
    status=1
  fi
fi
if [ "$run_scenarios" = 1 ]; then
  run_step "UI driver scenarios (report only)" with_time_limit cargo test -p mast-ui-driver --test scenarios \
    -- --ignored run_all_scenarios --test-threads=1 --nocapture || true
fi

if [ -n "$build_pid" ]; then
  if run_step "Wait for parallel installed build" wait "$build_pid"; then
    echo "installed build ok: target/release-build/installed/mast"
  else
    echo "installed build FAILED, see target/release-build.log" >&2; status=1
  fi
fi
# The clean check builds and inspects the installed binary before any stamp is written.
if [ "$status" = 0 ]; then
  run_step "Installed build containment" scripts/check-installed-clean.sh || status=1
fi
# Budget tests (post-mortem 2026-11-16, P1) always run here, whatever the diff selected, so the
# perf-gate stamp can name them. Any failure is a new failure and blocks the stamp.
budget_json="[]"
if [ $status = 0 ]; then
  budget_log="$(mktemp "${TMPDIR:-/tmp}/budget-tests.XXXXXX")"
  budget_test() {
    with_time_limit "$@" 2>&1 | tee -a "$budget_log"
  }
  engine_budget=(cargo nextest run --profile release -p mast-engine --test engine -E 'test(/^idle_spawn_budget::/)' --no-capture)
  if run_step "Engine budget compile" with_time_limit "${engine_budget[@]}" --no-run; then
    run_step "Engine idle budget test" budget_test "${engine_budget[@]}" || status=1
  else
    status=1
  fi
  if run_step "UI budget compile" with_time_limit cargo test -p mast-ui --lib --no-run; then
    run_step "UI change request budget test" budget_test cargo test -p mast-ui --lib \
      change_request_retries_stay_within_a_budget -- --test-threads=1 || status=1
    run_step "UI index budget test" budget_test cargo test -p mast-ui --lib \
      the_index_is_built_once_per_snapshot -- --test-threads=1 || status=1
  else
    status=1
  fi
  # Wall-clock budgets, enforced only under the nextest `budget` profile (one test at a time, no
  # default filter): in the parallel suites they print their times but do not fail on a loaded host.
  latency_budgets='(binary(engine) & test(/^work_outline_rpc::mutations_stay_fast_on_a_large_local_registry$/)) | (package(mast-engine) & kind(lib) & test(/^workspace_files::symbols::tests::checkout_index_budget_and_no_changes$/)) | (package(mast-engine) & kind(lib) & test(/^workspace_host::tests::archive_publish_stays_cheap_on_a_large_registry$/)) | (package(mast-ui) & kind(lib) & test(/::layout_budget_reuses_revision_and_bucket$/))'
  latency_budget=(cargo nextest run --profile budget -p mast-engine -p mast-ui --no-capture -E "$latency_budgets")
  if run_step "Latency budget compile" with_time_limit "${latency_budget[@]}" --no-run; then
    run_step "Latency budget tests" budget_test "${latency_budget[@]}" || status=1
  else
    status=1
  fi
  if [ "$status" = 0 ]; then
    budget_json="$(python3 -I - "$budget_log" <<'PY'
import json, re, sys
text = open(sys.argv[1]).read()
out = []
m = re.search(r"idle budget: (\d+) git spawns .*?budget (\d+)", text)
if m:
    out.append({"name": "mast-engine::idle_spawn_budget", "result": "pass", "git_spawns": int(m[1]), "budget": int(m[2])})
for name in re.findall(r"^test (\S+::\S+) \.\.\. ok$", text, re.M):
    out.append({"name": "mast-ui::" + name, "result": "pass"})
print(json.dumps(out))
PY
)"
    case "$budget_json" in *idle_spawn_budget*change_request*the_index*|*idle_spawn_budget*the_index*change_request*) ;; *) echo "budget tests did not all report a pass: $budget_json" >&2; status=1 ;; esac
  fi
  rm -f "$budget_log"
fi
if [ $status = 0 ]; then
  echo "RESULT: pass"
  run_step "Write release gate stamp" python3 -I "$(dirname "$0")/perf-gate.py" write --section release_tests --json \
    "$(python3 -I -c 'import json,sys; print(json.dumps({"result":"pass","selection":sys.argv[1],"base":sys.argv[3],"budget_tests":json.loads(sys.argv[2])}))' "${selection:-none} (base $base_ref)" "$budget_json" "$base_sha")" || true
else
  echo "RESULT: FAIL"
fi
exit $status
