#!/usr/bin/env bash
# Flaky-test handling in the release gate (scripts/release_flaky.py, scripts/run_release_tests.sh,
# scripts/perf-gate.py): a test that passes on retry is reported (FLAKY:) and recorded in the stamp;
# a test that fails every attempt, or too many flaky tests, still fails the run. No real cargo: the
# end-to-end runs use a mock cargo in a throwaway repo.
set -uo pipefail
scripts="$(cd "$(dirname "$0")/.." && pwd)"
helper="$scripts/release_flaky.py"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/release-flaky-test.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT
fails=0
ok() { echo "ok: $1"; }
bad() { echo "FAIL: $1"; fails=$((fails + 1)); }
has() { grep -Fq -- "$2" <<<"$1" && ok "$3" || { bad "$3 (output lacks '$2')"; printf '%s\n' "$1" | tail -40; }; }
lacks() { grep -Fq -- "$2" <<<"$1" && { bad "$3 (output has '$2')"; printf '%s\n' "$1" | tail -40; } || ok "$3"; }
H() { python3 -I "$helper" "$@"; }

# --- nextest JUnit: flaky pass, hard failure after retries, plain pass.
cat > "$tmp/junit.xml" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="3" failures="1" errors="0">
  <testsuite name="mast-mcp::peer" tests="3" failures="1" errors="0">
    <testcase name="peer_worker_handoff_lease" classname="mast-mcp::peer" time="1.0">
      <flakyFailure type="test failure with exit code 101" timestamp="t" time="0.5"><system-err>operationConflict</system-err></flakyFailure>
    </testcase>
    <testcase name="always_broken" classname="mast-mcp::peer" time="1.0">
      <failure type="test failure with exit code 101"/>
      <rerunFailure type="test failure with exit code 101"/>
      <rerunFailure type="test failure with exit code 101"/>
    </testcase>
    <testcase name="steady" classname="mast-mcp::peer" time="1.0"/>
    <testcase name="timed_out_then_passed" classname="mast-engine::engine" time="1.0">
      <flakyError type="test timeout"/>
      <flakyFailure type="test failure"/>
    </testcase>
  </testsuite>
</testsuites>
XML
H junit "$tmp/junit.xml" "$tmp/list1"
out="$(H json "$tmp/list1")"
python3 -I -c 'import json,sys
got = json.loads(sys.argv[1])
assert got == [
  {"suite": "nextest", "name": "mast-mcp::peer peer_worker_handoff_lease", "attempts": 2},
  {"suite": "nextest", "name": "mast-engine::engine timed_out_then_passed", "attempts": 3},
], got' "$out" && ok "junit: flaky passes listed with attempts; hard failure and plain pass are not" || bad "junit parse: $out"
out="$(H junit "$tmp/missing.xml" "$tmp/list1" 2>&1)"; code=$?
[ $code = 1 ] && ok "junit: a missing report is an error, not zero flaky tests" || bad "junit: missing report exit $code"
has "$out" "no JUnit report" "junit: says the report is missing"
sed 's/peer_worker_handoff_lease/idle_spawn_budget::idle_engine_stays_within_budget/' "$tmp/junit.xml" > "$tmp/junit-budget.xml"
out="$(H junit "$tmp/junit-budget.xml" "$tmp/list-budget" 2>&1)"; code=$?
[ $code = 1 ] && ok "junit: a budget test that passed only on retry fails" || bad "junit: budget flaky exit $code"
has "$out" "budget test(s) passed only on retry" "junit: names the budget flaky test"

# --- report and the flaky cap.
out="$(H report "$tmp/list1" 3 2>&1)"; code=$?
[ $code = 0 ] && ok "report: 2 flaky within the limit passes" || bad "report exit $code"
has "$out" "FLAKY: 2 test(s) failed and then passed on retry" "report: count line"
has "$out" "FLAKY:   [nextest] mast-mcp::peer peer_worker_handoff_lease (passed on attempt 2)" "report: names each test"
out="$(H report "$tmp/list1" 1 2>&1)"; code=$?
[ $code = 1 ] && ok "report: more flaky tests than the limit fails" || bad "report over limit exit $code"
has "$out" "more than the limit of 1" "report: says why it failed"
out="$(H report "$tmp/none" 3 2>&1)"
has "$out" "FLAKY: 0 test(s)" "report: an empty run says so"

# --- libtest retries with a fake test command.
# MODE: pass | flaky | hard | crash | nomatch | twobin | midcrash | prebanner | budget |
#       stuck | hang | signaled | slowretry (every run takes 2 s, the retries fail).
cat > "$tmp/faketest" <<'SH'
#!/usr/bin/env bash
# faketest MODE -- [libtest args]; a retry is "-- ... --exact NAME".
mode="$1"; shift; shift
case "$mode" in slowretry) sleep 2 ;; esac
case " $* " in *" --exact "*)
  all="$*"; name="${all##* --exact }"; name="${name%% *}"
  echo "running 1 test"
  case "$mode" in
    flaky) echo "test $name ... ok"; exit 0 ;;
    nomatch) echo "running 0 tests"; exit 0 ;;
    twobin) case "$name" in a::two) echo "test $name ... ok"; exit 0 ;; esac ;;
  esac
  printf '     Running unittests (target/debug/deps/unittests-0123)\ntest %s ... FAILED\n\nfailures:\n    %s\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n' "$name" "$name"; exit 101 ;;
esac
R() { printf '     Running %s (target/debug/deps/%s-0123)\n' "$1" "$1"; }
bin1="$(R unittests)"'\nrunning 2 tests\ntest a::one ... ok\ntest a::two ... FAILED\n\nfailures:\n\n---- a::two stdout ----\npanicked\n\nfailures:\n    a::two\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n\n'
case "$mode" in
  pass) R unittests; printf 'running 1 test\ntest a::one ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored\n'; exit 0 ;;
  crash) R unittests; echo "running 3 tests"; echo "error: process didn't exit successfully (signal: 6, SIGABRT)"; exit 101 ;;
  # Two binaries (cargo test --no-fail-fast): both have failures, the second's must be retried too.
  twobin) printf "$bin1"; R first_run; printf 'running 1 test\ntest first_run::boots ... FAILED\n\nfailures:\n    first_run::boots\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n'; exit 101 ;;
  # The second binary dies mid-run: its unrun tests cannot be retried by name.
  midcrash) printf "$bin1"; R first_run; printf 'running 4 tests\ntest first_run::boots ... ok\nerror: test failed (signal: 11, SIGSEGV)\n'; exit 101 ;;
  # The second binary exits during start-up, before its banner (a fallible pre-harness constructor).
  prebanner) printf "$bin1"; R first_run; echo "error: test failed, to rerun pass \`--test first_run\`"; exit 101 ;;
  # A complete failing summary, but a descendant keeps stdout open past the deadline.
  stuck) printf "$bin1"; ( exec sleep 30 ) & echo $! > "$FAKE_PIDFILE"; exit 101 ;;
  # A complete failing summary, then the run itself hangs.
  hang) printf "$bin1"; sleep 30; exit 101 ;;
  # A complete failing summary, then the run is killed by a signal (e.g. an outer alarm).
  signaled) printf "$bin1"; kill -ALRM $$ ;;
  budget) R unittests; printf 'running 1 test\ntest ui::change_request_retries_stay_within_a_budget ... FAILED\n\nfailures:\n    ui::change_request_retries_stay_within_a_budget\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n'; exit 101 ;;
  *) printf "$bin1"; exit 101 ;;
esac
SH
chmod +x "$tmp/faketest"
L() { local mode="$1" list="$2"; H libtest "$list" ui 2 "${3:-60}" -- "$tmp/faketest" "$mode" -- --test-threads=1; }
out="$(L pass "$tmp/lp" 2>&1)" && ok "libtest: a clean run passes" || bad "libtest clean"
[ ! -s "$tmp/lp" ] && ok "libtest: a clean run records nothing" || bad "libtest clean recorded"
out="$(L flaky "$tmp/lf" 2>&1)" && ok "libtest: a test that passes on retry passes the step" || bad "libtest flaky: $out"
has "$out" "ui: FLAKY a::two passed on attempt 2" "libtest: the flaky pass is printed"
has "$(H json "$tmp/lf")" '"name": "a::two"' "libtest: the flaky pass is recorded"
out="$(L hard "$tmp/lh" 2>&1)"; code=$?
[ $code = 101 ] && ok "libtest: a test failing every attempt fails the step" || bad "libtest hard exit $code"
has "$out" "RETRY 2/2 a::two" "libtest: retried twice before giving up"
has "$out" "failed on every attempt: a::two" "libtest: names the hard failure"
[ ! -s "$tmp/lh" ] && ok "libtest: a hard failure is not recorded as flaky" || bad "libtest hard recorded"
out="$(L crash "$tmp/lc" 2>&1)"; code=$?
[ $code = 101 ] && ok "libtest: a crash with no test names fails without retries" || bad "libtest crash exit $code"
lacks "$out" "RETRY" "libtest: nothing retried after a crash"
out="$(L nomatch "$tmp/ln" 2>&1)"; code=$?
[ $code != 0 ] && ok "libtest: a retry that runs no test is not a pass" || bad "libtest nomatch exit $code"
out="$(L twobin "$tmp/l2" 2>&1)"; code=$?
[ $code = 101 ] && ok "libtest: a hard failure in the second binary still fails the step" || bad "libtest twobin exit $code"
has "$out" "RETRY 1/2 first_run::boots" "libtest: failures from every binary are retried"
has "$out" "failed on every attempt: first_run::boots" "libtest: names the second binary's hard failure"
out="$(L midcrash "$tmp/lm" 2>&1)"; code=$?
[ $code = 101 ] && ok "libtest: a binary that dies mid-run fails the step" || bad "libtest midcrash exit $code"
lacks "$out" "RETRY" "libtest: nothing retried when a binary did not finish"
out="$(L prebanner "$tmp/lpb" 2>&1)"; code=$?
[ $code = 101 ] && ok "libtest: a binary that exits before its banner fails the step" || bad "libtest prebanner exit $code"
lacks "$out" "RETRY" "libtest: nothing retried when a launched binary printed no banner"
out="$(L budget "$tmp/lb" 2>&1)"; code=$?
[ $code = 101 ] && ok "libtest: a failed budget test fails the step" || bad "libtest budget exit $code"
lacks "$out" "RETRY" "libtest: budget tests are never retried"
[ ! -s "$tmp/lb" ] && ok "libtest: a budget failure is not recorded as flaky" || bad "libtest budget recorded"
export FAKE_PIDFILE="$tmp/stuck.pid"
start=$SECONDS; out="$(L stuck "$tmp/ls" 2 2>&1)"; code=$?; took=$((SECONDS - start))
[ $code = 124 ] && ok "libtest: a descendant holding stdout past the deadline is a timeout" || bad "libtest stuck exit $code"
[ $took -lt 15 ] && ok "libtest: the deadline holds while a descendant keeps stdout open (${took}s)" || bad "libtest stuck took ${took}s"
lacks "$out" "RETRY" "libtest: a timed-out run is not retried"
kill -0 "$(cat "$FAKE_PIDFILE")" 2>/dev/null && bad "libtest: the stuck descendant survived" || ok "libtest: the whole process group is killed on timeout"
[ ! -s "$tmp/ls" ] && ok "libtest: a timed-out run records nothing" || bad "libtest stuck recorded"
start=$SECONDS; out="$(L hang "$tmp/lhg" 2 2>&1)"; code=$?; took=$((SECONDS - start))
[ $code = 124 ] && [ $took -lt 15 ] && ok "libtest: a hung run times out (${took}s)" || bad "libtest hang exit $code after ${took}s"
lacks "$out" "RETRY" "libtest: a hung run is not retried"
out="$(L signaled "$tmp/lsg" 2>&1)"; code=$?
[ $code = 142 ] && ok "libtest: a run killed by a signal fails the step" || bad "libtest signaled exit $code"
lacks "$out" "RETRY" "libtest: a run killed by a signal is not retried"
out="$(L slowretry "$tmp/lsr" 5 2>&1)"; code=$?
[ $code = 124 ] && ok "libtest: one deadline covers the run and its retries" || bad "libtest slowretry exit $code"
has "$out" "of a::two timed out" "libtest: says the retries ran out of time"

# --- Every exit path of `libtest`, table-driven. planfake plays one outcome per invocation from
# FAKE_PLAN (first run, then each retry in order), so a row describes a whole step.
# First-run outcomes: pass | fail2 (a::two fails) | fail23 (a::two and a::three fail) | crash (a
# binary dies, Cargo reports the signal) | crashsum (complete summary plus a crashed binary) |
# signal (the run is killed) | hang | stuck (a child holds stdout) | prebanner | budget.
# colorfail2 (fail2 with Cargo's ANSI colours) | envpass (passes only under CARGO_TERM_COLOR=never).
# Retry outcomes: ok | colorok | fail | nomatch (exit 0, no test ran) | rcrash | rexit2 (the harness
# exits 2 before its summary, e.g. a failed assertion and process::exit(2)) | signal | hang.
cat > "$tmp/planfake" <<'SH'
#!/usr/bin/env bash
n=$(( $(cat "$FAKE_STATE" 2>/dev/null || echo 0) + 1 )); echo $n > "$FAKE_STATE"
IFS=: read -ra plan <<< "$FAKE_PLAN"; what="${plan[$((n - 1))]:-fail}"
all="$*"; name="${all##* --exact }"; name="${name%% *}"
R() { printf '     Running %s (target/debug/deps/%s-0123)\n' "$1" "$1"; }
fails() { # fails NAME... : one binary whose listed tests failed
  R unittests; printf 'running %s tests\ntest a::one ... ok\n' $(( $# + 1 ))
  for t; do echo "test $t ... FAILED"; done
  printf '\nfailures:\n'; for t; do echo "    $t"; done
  printf '\ntest result: FAILED. 1 passed; %s failed; 0 ignored\n\n' $#; }
crashmsg() { printf "error: test failed, to rerun pass \`--bin mast\`\n\nCaused by:\n  process didn't exit successfully: \`target/debug/deps/mast-0123\` (signal: 6, SIGABRT)\n"; }
case "$what" in
  pass) R unittests; printf 'running 1 test\ntest a::one ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored\n'; exit 0 ;;
  fail2) fails a::two; exit 101 ;;
  fail23) fails a::two a::three; exit 101 ;;
  crash) R unittests; printf 'running 2 tests\ntest a::one ... ok\n'; crashmsg; exit 101 ;;
  crashsum) fails a::two; crashmsg; exit 101 ;;
  # An ordinary failure whose captured output mentions a child's signal: not a crash, so retried.
  childsig) R unittests; printf 'running 2 tests\ntest a::one ... ok\ntest a::two ... FAILED\n\nfailures:\n\n---- a::two stdout ----\nchild exited (signal: 9 (SIGKILL))\nprocess didn'"'"'t exit successfully: `helper` (signal: 9, SIGKILL)\n\nfailures:\n    a::two\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored\n\n'
    echo "error: test failed, to rerun pass \`--bin mast\`"; exit 101 ;;
  prebanner) fails a::two; R first_run; echo "error: test failed, to rerun pass \`--test first_run\`"; exit 101 ;;
  budget) fails ui::retries_stay_within_a_budget; exit 101 ;;
  signal) fails a::two; kill -ABRT $$ ;;
  hang) fails a::two; sleep 30; exit 101 ;;
  stuck) fails a::two; ( exec sleep 30 ) & exit 101 ;;
  colorfail2) fails a::two | sed $'s/^     Running/\e[1m\e[92m     Running\e[0m/; s/FAILED/\e[31mFAILED\e[0m/'; exit 101 ;;
  envpass) [ "$CARGO_TERM_COLOR" = never ] || { echo "CARGO_TERM_COLOR=$CARGO_TERM_COLOR"; exit 3; }
    R unittests; printf 'running 1 test\ntest a::one ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored\n'; exit 0 ;;
  colorok) printf $'\e[1m\e[92m     Running\e[0m unittests src/main.rs (target/debug/deps/mast-0123)\n\nrunning 1 test\ntest %s ... \e[32mok\e[0m\n\ntest result: \e[32mok\e[0m. 1 passed; 0 failed; 0 ignored\n' "$name"; exit 0 ;;
  # Real Cargo output for a test binary that exits 2 before printing its summary.
  rexit2) printf '     Running unittests src/main.rs (target/debug/deps/mast-0123)\n\nrunning 1 test\n'
    printf "thread 'main' panicked at src/main.rs:12:5:\nassertion failed: setup\n"
    printf "error: test failed, to rerun pass \`--bin mast\`\n\nCaused by:\n  process didn't exit successfully: \`target/debug/deps/mast-0123 --exact %s --test-threads=1\` (exit status: 2)\n" "$name"; exit 101 ;;
  ok) R unittests; printf 'running 1 test\ntest %s ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored\n' "$name"; exit 0 ;;
  nomatch) R unittests; printf 'running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored\n'; exit 0 ;;
  fail) R unittests; printf 'running 1 test\ntest %s ... FAILED\n\nfailures:\n    %s\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n' "$name" "$name"; exit 101 ;;
  # A retry that crashes after its test line: Cargo exits 101 and reports the signal.
  rcrash) R unittests; printf 'running 1 test\ntest %s ... ' "$name"; echo; crashmsg; exit 101 ;;
esac
echo "planfake: unknown outcome $what"; exit 2
SH
chmod +x "$tmp/planfake"
# plan | timeout | exit | flaky recorded | retries run | what the row checks
while IFS='|' read -r plan secs want_code want_flaky want_retries label; do
  [ -z "$plan" ] && continue
  rm -f "$tmp/pstate" "$tmp/plist"
  start=$SECONDS
  out="$(FAKE_STATE="$tmp/pstate" FAKE_PLAN="$plan" H libtest "$tmp/plist" ui 2 "$secs" -- "$tmp/planfake" -- --test-threads=1 2>&1)"; code=$?
  took=$((SECONDS - start))
  got_flaky=$( [ -s "$tmp/plist" ] && wc -l < "$tmp/plist" || echo 0); got_flaky=$((got_flaky))
  got_retries=$(grep -c "RETRY" <<< "$out")
  summary="$(H report "$tmp/plist" 3 2>&1)"
  if [ "$code" = "$want_code" ] && [ "$got_flaky" = "$want_flaky" ] && [ "$got_retries" = "$want_retries" ] \
     && [ $took -lt $((secs + 10)) ] && grep -q "FLAKY: $want_flaky test(s)" <<< "$summary"; then
    ok "path [$plan]: $label"
  else
    bad "path [$plan] $label: exit $code (want $want_code), flaky $got_flaky (want $want_flaky), retries $got_retries (want $want_retries), ${took}s"
    printf '%s\n' "$out" | sed 's/^/    /' | tail -15
  fi
done <<'ROWS'
pass|60|0|0|0|clean pass
fail2:ok|60|0|1|1|flaky: passes on retry 1
fail2:fail:ok|60|0|1|2|flaky: passes on retry 2
fail2:fail:fail|60|101|0|2|hard failure after every retry
fail2:nomatch:ok|60|1|0|1|a retry that runs no test is terminal, not a pass
fail2:rexit2:ok|60|101|0|1|a retry whose harness exits 2 without a summary is terminal
fail23:ok:rexit2|60|101|1|2|an early harness exit on a later retry keeps the earlier flaky pass
colorfail2:ok|60|0|1|1|ANSI-coloured Cargo output still parses and retries
fail2:colorok|60|0|1|1|an ANSI-coloured retry pass counts
envpass|60|0|0|0|runs get CARGO_TERM_COLOR=never
fail23:ok:ok|60|0|2|2|two flaky tests in one binary
fail23:fail:fail:ok|60|101|1|3|one hard, one flaky: fails, the flaky pass still recorded
crash|60|101|0|0|crash on the first run: no retry
crashsum|60|101|0|0|crash reported beside a complete summary: no retry
childsig:ok|60|0|1|1|a signal in a test's captured output is not a crash: retried
prebanner|60|101|0|0|binary exits before its banner: no retry
budget|60|101|0|0|budget failure: no retry
signal|60|134|0|0|first run killed by a signal: no retry
hang|2|124|0|0|first run hangs: timeout, no retry
stuck|2|124|0|0|a child holds stdout: timeout, no retry
fail2:rcrash:ok|60|101|0|1|crash on retry 1 is terminal: retry 2 never runs
fail2:signal:ok|60|134|0|1|retry killed by a signal is terminal
fail2:hang|3|124|0|1|retry hangs: timeout
fail23:ok:rcrash|60|101|1|2|crash on a later test's retry keeps the earlier flaky pass
fail23:ok:hang|4|124|1|2|timeout on a later test's retry keeps the earlier flaky pass
ROWS
# Missing JUnit is the other way a run could lose its flaky list; `junit` covers it above.

# --- End to end: run_release_tests.sh --all in a throwaway repo with a mock cargo.
repo="$tmp/repo"; mkdir -p "$repo/scripts/tests" "$repo/crates/core" "$repo/bin"
cp "$scripts/run_release_tests.sh" "$scripts/release_flaky.py" "$scripts/perf-gate.py" "$repo/scripts/"
for s in test-release-selection.sh test-release-flaky.sh; do printf '#!/bin/sh\nexit 0\n' > "$repo/scripts/tests/$s"; done
for s in test-ui-preview-server.py test-ui-flow.py; do echo 'pass' > "$repo/scripts/tests/$s"; done
printf '#!/bin/sh\necho containment ok\n' > "$repo/scripts/check-installed-clean.sh"
chmod +x "$repo/scripts/"*.sh "$repo/scripts/tests/"*.sh
cat > "$repo/bin/cargo" <<'SH'
#!/usr/bin/env bash
# Mock cargo. MOCK_NEXTEST: pass | flaky | hard | many | nojunit | budgetflaky.
# MOCK_UI: pass | flaky | hard.  MOCK_MAST: pass | firstrun (bin mast flaky, first_run hard).
args=" $* "
case "$args" in *" metadata "*)
  printf '{"workspace_root":"%s","target_directory":"%s/target","packages":[
    {"id":"core","name":"core","manifest_path":"%s/crates/core/Cargo.toml","dependencies":[]},
    {"id":"mast","name":"mast","manifest_path":"%s/crates/mast/Cargo.toml","dependencies":[]},
    {"id":"mast-ui","name":"mast-ui","manifest_path":"%s/crates/mast-ui/Cargo.toml","dependencies":[]}]}\n' \
    "$PWD" "$PWD" "$PWD" "$PWD" "$PWD"; exit 0 ;;
esac
case "$args" in *" --no-run "*) exit 0 ;; esac
case "$args" in *idle_spawn_budget*)
  case "$args" in *" --retries 0 "*) ;; *) echo "budget run without --retries 0"; exit 1 ;; esac
  echo "idle budget: 3 git spawns in 60 s, budget 10"; exit 0 ;;
esac
case "$args" in *" change_request_retries_stay_within_a_budget "*|*" the_index_is_built_once_per_snapshot "*)
  name="$(printf '%s\n' $args | grep -E 'budget|snapshot' | head -1)"
  echo "test ui::$name ... ok"; exit 0 ;;
esac
junit() { # junit <testcase elements...>: to the path the gate's --tool-config-file names, if any
  local out=target/nextest/release/junit.xml
  case "$args" in *" --tool-config-file "*)
    cfg="${args##* --tool-config-file }"; cfg="${cfg%% *}"; cfg="${cfg#*:}"
    out="$(sed -n 's/^path = "\(.*\)"$/\1/p' "$cfg")" ;;
  esac
  mkdir -p "$(dirname "$out")"
  { echo '<testsuites><testsuite name="core">'; printf '%s\n' "$@"; echo '</testsuite></testsuites>'; } > "$out"
}
flaky_case() { echo "<testcase name=\"$1\" classname=\"core::t\"><flakyFailure type=\"x\"/></testcase>"; }
case "$args" in *" nextest run "*)
  case "${MOCK_NEXTEST:-pass}" in
    pass) junit '<testcase name="steady" classname="core::t"/>'; exit 0 ;;
    flaky) junit "$(flaky_case lease_conflict)"; echo "TRY 2 PASS core::t lease_conflict"; exit 0 ;;
    many) junit "$(flaky_case f1)" "$(flaky_case f2)" "$(flaky_case f3)" "$(flaky_case f4)"; exit 0 ;;
    nojunit) echo "nextest ran but wrote no report"; exit 0 ;;
    # Another nextest run in the same checkout writes a clean report to the shared default path.
    competing) junit "$(flaky_case f1)" "$(flaky_case f2)"
      mkdir -p target/nextest/release; echo '<testsuites><testsuite name="core"><testcase name="steady" classname="core::t"/></testsuite></testsuites>' > target/nextest/release/junit.xml
      exit 0 ;;
    budgetflaky) junit "$(flaky_case 'idle_spawn_budget::idle')"; exit 0 ;;
    hard) junit '<testcase name="broken" classname="core::t"><failure type="x"/><rerunFailure type="x"/><rerunFailure type="x"/></testcase>'; exit 100 ;;
  esac ;;
esac
case "$args" in *" -p mast --bin mast --test first_run "*)
  # Without --no-fail-fast cargo stops after the first failing binary and first_run never runs.
  case "$args" in *" --no-fail-fast "*) ;; *) nff=0 ;; esac
  case "$args" in *" --exact "*)
    name="${args##* --exact }"; name="${name%% *}"
    if [ "$name" = mast::flaky ]; then echo "test $name ... ok"; exit 0; fi
    printf '     Running unittests (target/debug/deps/x-0123)\nrunning 1 test\ntest %s ... FAILED\n\nfailures:\n    %s\n\ntest result: FAILED. 0 passed; 1 failed\n' "$name" "$name"; exit 101 ;;
  esac
  R() { printf '     Running %s (target/debug/deps/%s-0123)\n' "$1" "$1"; }
  if [ "${MOCK_MAST:-pass}" = pass ]; then R unittests; R first_run; printf 'running 0 tests\n\ntest result: ok. 0 passed; 0 failed\n\nrunning 1 test\ntest mast::a ... ok\n\ntest result: ok. 1 passed; 0 failed\n'; exit 0; fi
  R unittests; printf 'running 1 test\ntest mast::flaky ... FAILED\n\nfailures:\n    mast::flaky\n\ntest result: FAILED. 0 passed; 1 failed\n\n'
  [ "${nff:-1}" = 0 ] && exit 101
  R first_run
  if [ "${MOCK_MAST}" = prebanner ]; then echo "error: test failed, to rerun pass \`--test first_run\`"; exit 101; fi
  printf 'running 1 test\ntest first_run::boots ... FAILED\n\nfailures:\n    first_run::boots\n\ntest result: FAILED. 0 passed; 1 failed\n'; exit 101 ;;
esac
case "$args" in *" -p mast-ui --lib "*)
  case "$args" in *" --exact "*)
    name="${args##* --exact }"; name="${name%% *}"
    if [ "${MOCK_UI:-pass}" = flaky ]; then echo "test $name ... ok"; exit 0; fi
    printf '     Running unittests (target/debug/deps/x-0123)\nrunning 1 test\ntest %s ... FAILED\n\nfailures:\n    %s\n\ntest result: FAILED. 0 passed; 1 failed\n' "$name" "$name"; exit 101 ;;
  esac
  printf '     Running unittests (target/debug/deps/mast_ui-0123)\n'
  if [ "${MOCK_UI:-pass}" = pass ]; then printf 'running 1 test\ntest ui::a ... ok\n\ntest result: ok. 1 passed; 0 failed\n'; exit 0; fi
  printf 'running 1 test\ntest ui::a ... FAILED\n\nfailures:\n    ui::a\n\ntest result: FAILED. 0 passed; 1 failed\n'; exit 101 ;;
esac
echo "test result: ok. 1 passed"; exit 0
SH
printf '#!/bin/sh\nexit 0\n' > "$repo/bin/cargo-nextest"
chmod +x "$repo/bin/cargo" "$repo/bin/cargo-nextest"
printf 'target/\nbin/\n' > "$repo/.gitignore"
touch "$repo/crates/core/lib.rs"
git -C "$repo" init -q -b main && git -C "$repo" add -A &&
  git -C "$repo" -c user.name=t -c user.email=t@example.invalid commit -qm base
stamp="$repo/target/perf-gate/$(git -C "$repo" rev-parse HEAD).json"
gate() { # gate NEXTEST_MODE UI_MODE [args]
  local n="$1" u="$2"; shift 2
  rm -rf "$repo/target"
  (cd "$repo" && PATH="$repo/bin:$PATH" MOCK_NEXTEST="$n" MOCK_UI="$u" MOCK_MAST="${MOCK_MAST:-pass}" bash scripts/run_release_tests.sh --all "$@" HEAD 2>&1)
}
stamp_has() { python3 -I -c 'import json,sys; s=json.load(open(sys.argv[1])); assert eval(sys.argv[2]), s' "$stamp" "$1" 2>/dev/null; }

out="$(gate pass pass)"; code=$?
[ $code = 0 ] && ok "gate: a clean run passes" || { bad "gate clean exit $code"; printf '%s\n' "$out" | tail -30; }
has "$out" "FLAKY: 0 test(s)" "gate: a clean run prints an empty FLAKY: section"
stamp_has 's["flaky_tests"] == [] and s["flaky_count"] == 0' && ok "gate: a clean stamp records 0 flaky" || bad "gate clean stamp"

out="$(gate flaky flaky)"; code=$?
[ $code = 0 ] && ok "gate: nextest and mast-ui flaky passes do not fail the run" || { bad "gate flaky exit $code"; printf '%s\n' "$out" | tail -30; }
has "$out" "FLAKY: 2 test(s) failed and then passed on retry" "gate: FLAKY: counts both suites"
has "$out" "FLAKY:   [nextest] core::t lease_conflict (passed on attempt 2)" "gate: lists the nextest flaky test"
has "$out" "FLAKY:   [mast-ui] ui::a (passed on attempt 2)" "gate: lists the mast-ui flaky test"
has "$out" "RESULT: pass" "gate: flaky run passes"
stamp_has 's["flaky_count"] == 2 and {t["suite"] for t in s["flaky_tests"]} == {"nextest", "mast-ui"}' &&
  ok "gate: the stamp records the flaky list and count" || bad "gate flaky stamp: $(cat "$stamp" 2>/dev/null)"
out="$(cd "$repo" && python3 -I scripts/perf-gate.py check --release-only 2>&1)"; code=$?
[ $code = 0 ] && ok "perf-gate check: a stamp with flaky passes still satisfies the gate" || bad "check exit $code: $out"
has "$out" "2 flaky test(s) passed on retry" "perf-gate check: prints the flaky count for land-main"
has "$out" "FLAKY [nextest] core::t lease_conflict (attempt 2)" "perf-gate check: names the flaky tests"

out="$(gate hard pass)"; code=$?
[ $code = 1 ] && ok "gate: a nextest test failing every attempt fails the run" || bad "gate hard exit $code"
has "$out" "RESULT: FAIL" "gate: hard nextest failure prints RESULT: FAIL"
[ ! -e "$stamp" ] && ok "gate: no stamp after a hard failure" || bad "gate hard wrote a stamp"

out="$(gate pass hard)"; code=$?
[ $code = 1 ] && ok "gate: a mast-ui test failing every attempt fails the run" || bad "gate ui hard exit $code"
has "$out" "mast-ui: failed on every attempt: ui::a" "gate: names the mast-ui hard failure"
[ ! -e "$stamp" ] && ok "gate: no stamp after a mast-ui hard failure" || bad "gate ui hard wrote a stamp"

out="$(gate many pass)"; code=$?
[ $code = 1 ] && ok "gate: 4 flaky tests (over the default limit of 3) fail the run" || bad "gate many exit $code"
has "$out" "more than the limit of 3" "gate: says the flaky limit failed it"
[ ! -e "$stamp" ] && ok "gate: no stamp when there are too many flaky tests" || bad "gate many wrote a stamp"
out="$(gate many pass --max-flaky 4)"; code=$?
[ $code = 0 ] && ok "gate: --max-flaky raises the limit" || bad "gate --max-flaky exit $code"

out="$(gate nojunit pass)"; code=$?
[ $code = 1 ] && ok "gate: a missing nextest JUnit report fails the run" || bad "gate nojunit exit $code"
has "$out" "no JUnit report" "gate: says the JUnit report is missing"
[ ! -e "$stamp" ] && ok "gate: no stamp (and no zero-flaky claim) without the JUnit report" || bad "gate nojunit wrote a stamp"

out="$(gate competing pass)"; code=$?
[ $code = 0 ] && ok "gate: a run with a competing nextest report passes" || bad "gate competing exit $code"
stamp_has 's["flaky_count"] == 2' && ok "gate: the flaky list comes from this run's own JUnit report" ||
  bad "gate competing stamp: $(cat "$stamp" 2>/dev/null)"

out="$(MOCK_MAST=prebanner gate pass pass)"; code=$?
[ $code = 1 ] && ok "gate: first_run exiting before its banner fails the run despite a flaky unit test" || bad "gate prebanner exit $code"
lacks "$out" "RETRY" "gate: nothing retried when first_run printed no banner"
[ ! -e "$stamp" ] && ok "gate: no stamp when first_run exited before its banner" || bad "gate prebanner wrote a stamp"

out="$(gate budgetflaky pass)"; code=$?
[ $code = 1 ] && ok "gate: a budget test that passed only on retry fails the run" || bad "gate budgetflaky exit $code"
[ ! -e "$stamp" ] && ok "gate: no stamp after a budget flaky pass" || bad "gate budgetflaky wrote a stamp"

out="$(MOCK_MAST=firstrun gate pass pass)"; code=$?
[ $code = 1 ] && ok "gate: a mast failure does not skip first_run (its hard failure fails the run)" || bad "gate firstrun exit $code"
has "$out" "mast: FLAKY mast::flaky passed on attempt 2" "gate: the mast binary's flaky test is retried"
has "$out" "mast: failed on every attempt: first_run::boots" "gate: first_run ran and its failure is reported"
[ ! -e "$stamp" ] && ok "gate: no stamp when first_run fails" || bad "gate firstrun wrote a stamp"

[ "$fails" = 0 ] && echo "release flaky tests passed" || { echo "$fails release flaky test(s) failed"; exit 1; }
