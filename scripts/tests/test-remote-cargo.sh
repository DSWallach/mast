#!/bin/sh
# Tests scripts/remote-cargo.sh on this machine: a fake `ssh` runs the remote script locally, and
# fake `flock`, `setsid` and `cargo` stand in for the build host's tools. Needs perl (for setsid).
# Run: sh scripts/tests/test-remote-cargo.sh
set -u

here=$(cd "$(dirname "$0")" && pwd)
script=$here/../remote-cargo.sh
tmp=$(mktemp -d /tmp/rc-test.XXXXXX)
tag=rctest$$
failures=0
trap 'rm -rf "$tmp"; rm -f /tmp/$tag-* /tmp/remote-cargo-slot-$tag*; exit "$failures"' EXIT INT TERM

mkdir -p "$tmp/bin" "$tmp/home/.cargo/bin" "$tmp/wt"
REAL_FLOCK=$(command -v flock)
export REAL_FLOCK
cat > "$tmp/bin/ssh" <<'EOF'
#!/bin/sh
# The remote command is the last argument; stdin carries the script.
for last; do :; done
exec ${RC_SH:-sh} -c "$last"
EOF
cat > "$tmp/bin/flock" <<'EOF'
#!/bin/sh
# No-op unless FAKE_FLOCK_REAL is set (the device-lock tests need real locks).
if [ -n "${FAKE_FLOCK_REAL:-}" ]; then exec "$REAL_FLOCK" "$@"; fi
exit 0
EOF
cat > "$tmp/bin/df" <<'EOF'
#!/bin/sh
# Fake `df -Pk`: one data line whose Available column is FAKE_DF_AVAIL_KIB.
[ -z "${FAKE_DF_FAIL:-}" ] || exit 1
echo "Filesystem 1024-blocks Used Available Capacity Mounted on"
# A path under FAKE_DF_ALT_DIR (after symlinks) is on a second filesystem with FAKE_DF_ALT_AVAIL_KIB.
for last; do :; done
real=$(readlink -f "$last" 2>/dev/null || echo "$last")
case "${FAKE_DF_ALT_DIR:-}" in ('') ;; (*)
    case $real in ("$FAKE_DF_ALT_DIR"*) echo "/dev/alt 1 1 ${FAKE_DF_ALT_AVAIL_KIB:-104857600} 1% /alt"; exit 0 ;; esac ;;
esac
# FAKE_DF_FREED_MARKER: once that file is gone (a fake prune deleted it), FAKE_DF_FREED_KIB more is free.
avail=${FAKE_DF_AVAIL_KIB:-104857600}
if [ -n "${FAKE_DF_FREED_MARKER:-}" ] && [ ! -e "$FAKE_DF_FREED_MARKER" ]; then avail=$((avail + ${FAKE_DF_FREED_KIB:-0})); fi
echo "/dev/fake 1 1 $avail 1% /"
EOF
cat > "$tmp/bin/stat" <<'EOF'
#!/bin/sh
# Fake `stat -c %d`: a path under FAKE_DF_ALT_DIR is on device 99999, everything else on the real one.
for last; do :; done
real=$(readlink -f "$last" 2>/dev/null || echo "$last")
case "${FAKE_DF_ALT_DIR:-}" in ('') ;; (*) case $real in ("$FAKE_DF_ALT_DIR"*) echo 99999; exit 0 ;; esac ;; esac
exec /usr/bin/stat "$@"
EOF
cat > "$tmp/bin/setsid" <<'EOF'
#!/bin/sh
sleep "${FAKE_SETSID_DELAY:-0}"
if [ -n "${FAKE_RUNNER_LOG:-}" ]; then ln -s / "/tmp/$FAKE_RUNNER_LOG.log"; fi
if [ -n "${FAKE_RUNNER_CWD:-}" ]; then rmdir "$FAKE_RUNNER_CWD"; fi
exec perl -e 'use POSIX; POSIX::setsid(); exec @ARGV' "$@"
EOF
cat > "$tmp/home/.cargo/bin/cargo" <<'EOF'
#!/bin/sh
echo "$@" >> "$FAKE_CARGO_DIR/ran"
case $1 in
ok) echo "test result: ok. 1 passed" ;;
fail) echo "error: boom"; exit 3 ;;
exit-code) exit "$2" ;;
sleep) sleep 60 & echo $! > "$FAKE_CARGO_DIR/sleep.pid"; wait ;;
stubborn) trap "" TERM; sleep 60 & echo $! > "$FAKE_CARGO_DIR/sleep.pid"; wait ;;
env) echo "INC=${CARGO_INCREMENTAL-} TGT=${CARGO_TARGET_DIR-}" ;;
jobs) echo "JOBS=${CARGO_BUILD_JOBS-} NT=${NEXTEST_TEST_THREADS-} RT=${RUST_TEST_THREADS-}" ;;
daemon) sleep 30 & echo $! > "$FAKE_CARGO_DIR/daemon.pid"; echo "test result: ok. 1 passed" ;;
list) echo a; echo b; echo c ;;
list0) ;;
listfail) echo a; exit 1 ;;
mixed) echo "test result: FAILED. 4 passed; 2 failed; 1 ignored; 0 measured" ;;
nextest)
    # A nextest run: FAIL lines repeat in the final summary, captured output holds a "test result"
    # line and an earlier "Summary" line; only the last Summary line counts.
    echo "     Summary [   0.1s] 1 test run: 1 passed, 0 skipped"
    echo "        FAIL [   1.0s] crate::a"
    echo "--- STDOUT: crate::a ---"
    echo "test result: FAILED. 9 passed; 7 failed; 5 ignored"
    echo "     Summary [   2.0s] 6 tests run: 3 passed (1 slow), 2 failed, 1 timed out, 4 skipped"
    echo "        FAIL [   1.0s] crate::a"
    echo "        FAIL [   1.0s] crate::b" ;;
tmpdir) echo "TMP=$TMPDIR"; echo x > "$TMPDIR/fixture" && echo "test result: ok. 1 passed" ;;
movelist) git update-ref -m "by hand" --no-deref HEAD "$2"; echo a; echo b ;;
clean)
    # FAKE_CLEAN_TARGET: behave like cargo clean (remove the target dir; through a link, the link).
    if [ -n "${FAKE_CLEAN_TARGET:-}" ]; then echo "CLEANED=$CARGO_TARGET_DIR"; rm -rf "$CARGO_TARGET_DIR"; exit 0; fi
    git clean -fdq; echo "test result: ok. 1 passed" ;;
+nightly) [ "$2 $3" = "--locked clean" ] && echo "CLEANED=$CARGO_TARGET_DIR" && rm -rf "$CARGO_TARGET_DIR" ;;
rmlink) rm -f "$CARGO_TARGET_DIR"; echo "test result: ok. 1 passed" ;;
pause) sleep "$2"; echo "test result: ok. 1 passed" ;;
sccache) echo "SCCACHE_CACHE_SIZE=${SCCACHE_CACHE_SIZE-unset}" ;;
untracked) echo new > made-by-the-job; echo "test result: ok. 1 passed" ;;
movehead) git update-ref -m "by hand" --no-deref HEAD "$2"; git update-ref -m "by hand" --no-deref HEAD "$3"; echo "test result: ok. 1 passed" ;;
esac
EOF
# A fake sccache: --start-server records the TMPDIR the server would keep.
cat > "$tmp/home/.cargo/bin/sccache" <<'EOF'
#!/bin/sh
[ "${1:-}" = --start-server ] && echo "SERVER_TMPDIR=${TMPDIR:-unset}" >> "$HOME/sccache-start.log"
exit 0
EOF
chmod +x "$tmp"/bin/* "$tmp/home/.cargo/bin/cargo" "$tmp/home/.cargo/bin/sccache"
[ -n "${RC_SH:-}" ] && ln -s "$(command -v "$RC_SH")" "$tmp/bin/sh"
export PATH="$tmp/bin:$PATH" HOME="$tmp/home" FAKE_CARGO_DIR="$tmp" REMOTE_CARGO_DIR_LOCK_PREFIX="$tmp/dir-" \
    REMOTE_CARGO_QUIET_LOCK="$tmp/initial-quiet.lock"

rc() { ${RC_SH:-sh} "$script" "$@"; }
pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; failures=$((failures + 1)); }
# check <description> <expected exit> <output must contain> -- <command...>
check() {
    desc=$1 want=$2 text=$3
    shift 4
    out=$("$@" 2>&1) && got=0 || got=$?
    if [ "$got" = "$want" ] && case $out in *"$text"*) true ;; *) false ;; esac; then pass "$desc"
    else fail "$desc: exit $got (want $want), output: $out"; fi
}

check "start refuses a command that is not cargo" 2 "only a cargo command" -- \
    rc start h "$tmp/wt" $tag $tag-nocargo -- sh -c true
[ ! -e "/tmp/$tag-nocargo.pid" ] && pass "a refused start leaves no files" || fail "a refused start left files"
check "start refuses another repository script" 2 "only a cargo command" -- \
    rc start h "$tmp/wt" $tag $tag-noscript -- scripts/perf-gate.py check
check "start refuses a path that only ends like the release runner" 2 "only a cargo command" -- \
    rc start h "$tmp/wt" $tag $tag-noscript2 -- /tmp/scripts/run_release_tests.sh
mkdir -p "$tmp/wt-rel/scripts"
printf '#!/bin/sh\necho "release run $*"\necho "test result: ok. 1 passed"\n' > "$tmp/wt-rel/scripts/run_release_tests.sh"
chmod +x "$tmp/wt-rel/scripts/run_release_tests.sh"
check "start runs the worktree's release-test runner" 0 "started $tag-rel" -- \
    rc start h "$tmp/wt-rel" $tag $tag-rel -- scripts/run_release_tests.sh 0123abc
check "the release-test run finishes with its arguments" 0 "exit 0" -- rc wait h $tag-rel 20s
grep -q "release run 0123abc" "/tmp/$tag-rel.log" && pass "the release runner got its base argument" \
    || fail "the release runner log lacks its argument: $(cat "/tmp/$tag-rel.log" 2>/dev/null)"

check "start launches a cargo job" 0 "started $tag-ok" -- rc start h "$tmp/wt" $tag $tag-ok -- cargo ok
check "wait reports the job's success" 0 "exit 0" -- rc wait h $tag-ok 20s
check "status of a finished job" 0 "exit 0" -- rc status h $tag-ok
check "stop of a finished job is a no-op" 0 "already finished" -- rc stop h $tag-ok
check "a name is single-use" 1 "name in use" -- rc start h "$tmp/wt" $tag $tag-ok -- cargo ok

check "start launches a failing job" 0 "started" -- rc start h "$tmp/wt" $tag $tag-fail -- cargo fail
check "wait reports the job's failure" 1 "error: boom" -- rc wait h $tag-fail 20s
check "unknown job" 2 "unknown job" -- rc wait h $tag-nope 5s

check "start without a slot env" 0 "started" -- rc start h "$tmp/wt" "$tag" "$tag-env-fallback" -- cargo env
check "missing slot env keeps the fallback target" 0 "TGT=$HOME/Work/mast-target-$tag" -- rc wait h "$tag-env-fallback" 20s

# Real 126/127 exits are ambiguous in POSIX sh and must never be scored.
for code in 126 127; do
    check "start a command returning $code" 0 "started" -- rc start h "$tmp/wt" "$tag" "$tag-ambiguous-$code" -- cargo exit-code "$code"
    check "wait excludes ambiguous $code" 1 "infrastructure ambiguous-exit-$code" -- rc wait h "$tag-ambiguous-$code" 20s
    printf '%s\n' "$code" > "/tmp/$tag-old-$code.exit"
    check "legacy status excludes ambiguous $code" 0 "infrastructure ambiguous-exit-$code" -- rc status h "$tag-old-$code"
done
export FAKE_RUNNER_CWD="$tmp/vanishing-cwd"
mkdir "$FAKE_RUNNER_CWD"
check "start records a vanished cwd" 0 "started" -- rc start h "$FAKE_RUNNER_CWD" "$tag" "$tag-cwd" -- cargo ok
unset FAKE_RUNNER_CWD
check "wait reports a cwd failure" 1 "infrastructure cwd" -- rc wait h "$tag-cwd" 20s
check "status reads a tagged result" 0 "infrastructure cwd" -- rc status h "$tag-cwd"
check "fence recognises a finished tagged job" 0 "infrastructure cwd" -- rc fence h "$tag-cwd"
check "stop preserves a tagged result" 0 "already finished: infrastructure cwd" -- rc stop h "$tag-cwd"

mkdir -p "$HOME/Work"
envf=$HOME/Work/mast-slot-$tag.env
printf '%s\n' '(' > "$envf"
check "start with a broken slot env" 0 "started" -- rc start h "$tmp/wt" "$tag" "$tag-env-error" -- cargo ok
check "wait reports a slot env failure" 1 "infrastructure slot-env" -- rc wait h "$tag-env-error" 20s
printf 'export PATH="%s"\n' "$tmp/wt" > "$envf"
check "start with Cargo unavailable" 0 "started" -- rc start h "$tmp/wt" "$tag" "$tag-missing-cargo" -- cargo ok
check "wait reports missing Cargo" 1 "infrastructure cargo-unavailable" -- rc wait h "$tag-missing-cargo" 20s
rm -f "$envf"
export FAKE_RUNNER_LOG=$tag-log-error
check "start with a log open failure" 0 "started" -- rc start h "$tmp/wt" "$tag" "$tag-log-error" -- cargo ok
unset FAKE_RUNNER_LOG
check "wait reports a log open failure" 1 "infrastructure log" -- rc wait h "$tag-log-error" 20s

# stop reaches the whole job, leaves the runner to write the marker, and frees the slot.
check "start a long job" 0 "started" -- rc start h "$tmp/wt" $tag $tag-long -- cargo sleep
check "the slot is busy while it runs" 1 "slot $tag busy" -- rc start h "$tmp/wt" $tag $tag-other -- cargo ok
check "status of a running job" 0 running -- rc status h $tag-long
sleep 1
check "stop ends the job" 0 "stopped: exit 143" -- rc stop h $tag-long
if kill -0 "$(cat "$tmp/sleep.pid")" 2>/dev/null; then fail "the job's child outlived stop"; kill "$(cat "$tmp/sleep.pid")"
else pass "the job's child is gone"; fi
check "wait after stop reports the stopped exit" 1 "exit 143" -- rc wait h $tag-long 20s
check "the slot is free after stop" 0 "started" -- rc start h "$tmp/wt" $tag $tag-after -- cargo ok
check "wait for the next job" 0 "exit 0" -- rc wait h $tag-after 20s

# A job that finishes while status is looking at it is finished, not dead. The fake `cat` makes the
# runner "finish" at the moment status reads the pid: it writes the exit marker and answers a dead pid.
REAL_CAT=$(command -v cat)
export REAL_CAT
cat > "$tmp/bin/cat" <<'EOF'
#!/bin/sh
if [ -n "${FAKE_FINISH:-}" ] && [ "$1" = "/tmp/$FAKE_FINISH.pid" ]; then
    echo 0 > "/tmp/$FAKE_FINISH.exit"
    echo 999999999
    exit 0
fi
exec "$REAL_CAT" "$@"
EOF
chmod +x "$tmp/bin/cat"
echo 999999999 > "/tmp/$tag-finishing.pid"
check "status of a job that finishes mid-check reports its exit" 0 "exit 0" -- \
    env FAKE_FINISH=$tag-finishing sh "$script" status h $tag-finishing
rm -f "/tmp/$tag-finishing.exit"
check "stop of a job that finishes mid-check finds it finished" 0 "already finished: exit 0" -- \
    env FAKE_FINISH=$tag-finishing sh "$script" stop h $tag-finishing
rm -f "$tmp/bin/cat"

# The runner can finish after alive has confirmed its identity, during the group lookup.
rc start h "$tmp/wt" "$tag" "$tag-pgid-race" -- cargo sleep
REAL_PS=$(command -v ps)
export REAL_PS
cat > "$tmp/bin/ps" <<'EOF'
#!/bin/sh
if [ "${1:-}" = "-o" ] && [ "${2:-}" = "pgid=" ] && [ -n "${FAKE_FINISH_PGID:-}" ]; then
    echo 0 > "/tmp/$FAKE_FINISH_PGID.exit"
    exit 1
fi
exec "$REAL_PS" "$@"
EOF
chmod +x "$tmp/bin/ps"
check "stop sees completion during the group lookup" 0 "already finished: exit 0" -- \
    env FAKE_FINISH_PGID="$tag-pgid-race" sh "$script" stop h "$tag-pgid-race"
rm -f "$tmp/bin/ps" "/tmp/$tag-pgid-race.exit"
check "the group was left for a verified stop" 0 "stopped: exit" -- rc stop h "$tag-pgid-race"

# A pid the host reused for another process is not the job: wait and status say it died, stop
# refuses and leaves the stranger alone.
sleep 60 & stranger=$!
echo $stranger > "/tmp/$tag-reuse.pid"
echo "Thu Jan  1 00:00:00 1970" | tr -s ' ' > "/tmp/$tag-reuse.start"
check "status ignores a reused pid" 1 died -- rc status h $tag-reuse
check "wait ignores a reused pid" 125 "died without exit marker" -- rc wait h $tag-reuse 5s
check "stop refuses a reused pid" 1 "not running" -- rc stop h $tag-reuse
kill -0 $stranger 2>/dev/null && pass "the reused pid's process was left alone" || fail "stop killed an unrelated process"
kill $stranger 2>/dev/null
# Without a recorded start time (a job from before it was recorded), the pid alone counts.
sleep 60 & stranger=$!
echo $stranger > "/tmp/$tag-old.pid"
check "a job without a start time is judged by its pid" 0 running -- rc status h $tag-old
# stop never signals a pid it cannot tell from a reused one.
check "stop refuses a pid with no recorded start time" 1 "refusing: no recorded start time" -- rc stop h $tag-old
kill -0 $stranger 2>/dev/null && pass "the unverified process was left alone" || fail "stop signalled an unverified process"
kill $stranger 2>/dev/null

# A runner that starts after the launcher gave up must not run the job.
export FAKE_SETSID_DELAY=7
check "a runner that is too late is refused" 1 "runner did not start" -- \
    rc start h "$tmp/wt" $tag $tag-late -- cargo ok
unset FAKE_SETSID_DELAY
sleep 4
if [ -e "/tmp/$tag-late.log" ] || [ -e "/tmp/$tag-late.exit" ] || [ -e "/tmp/$tag-late.pid" ]; then fail "a late runner ran the abandoned job"
else pass "a late runner exits without running"; fi
check "an abandoned name stays used" 1 "name in use" -- rc start h "$tmp/wt" $tag $tag-late -- cargo ok
check "the slot is free after an abandoned start" 0 "started" -- rc start h "$tmp/wt" $tag $tag-final -- cargo ok
check "wait for the final job" 0 "exit 0" -- rc wait h $tag-final 20s

# --device-serial: one job per device (host-wide lock) and a free-space floor. The real flock
# is used here, with a lock path of the test's own so it never touches a real device lock.
export FAKE_FLOCK_REAL=1 REMOTE_CARGO_DEVICE_LOCK="$tmp/device.lock" REMOTE_CARGO_DEVICE_WAIT=2
export FAKE_DF_AVAIL_KIB=$((60 * 1048576))
check "a start without the option ignores free space" 0 "started" -- \
    env FAKE_DF_AVAIL_KIB=$((1 * 1048576)) sh "$script" start h "$tmp/wt" ${tag}x $tag-nodev -- cargo ok
check "the job without the option finishes" 0 "exit 0" -- rc wait h $tag-nodev 20s
check "a bad device serial is a usage error" 2 "Usage" -- rc start --device-serial 'a b' h "$tmp/wt" $tag $tag-badser -- cargo ok
check "the option needs a serial" 2 "Usage" -- rc start --device-serial
check "a serial of - is refused" 2 "Usage" -- rc start --device-serial - h "$tmp/wt" $tag $tag-dash -- cargo ok

export FAKE_DF_AVAIL_KIB=$((10 * 1048576))
check "below 15 GiB free is refused" 1 "below the 15 GiB floor" -- \
    rc start --device-serial SER0 h "$tmp/wt" $tag $tag-lowdisk -- cargo ok
[ ! -e "/tmp/$tag-lowdisk.pid" ] && pass "a refused start leaves no pid file" || fail "a refused disk start left its pid file"
export FAKE_DF_AVAIL_KIB=$((20 * 1048576))
check "between 15 and 50 GiB starts with a warning" 0 "below the 50 GiB planning target" -- \
    rc start --device-serial SER0 h "$tmp/wt" $tag $tag-warn -- cargo ok
check "the warned job finishes" 0 "exit 0" -- rc wait h $tag-warn 20s
export FAKE_DF_AVAIL_KIB=$((60 * 1048576))

check "a device job starts" 0 "started $tag-dev1" -- rc start --device-serial SER1 h "$tmp/wt" $tag $tag-dev1 -- cargo sleep
check "a second job on the same device waits, then is refused" 1 "device SER2 busy" -- \
    rc start --device-serial SER2 h "$tmp/wt" ${tag}y $tag-dev2 -- cargo ok
check "the holder is named while the device lock is held" 1 "$tag-dev1" -- \
    rc start --device-serial SER2 h "$tmp/wt" ${tag}y $tag-dev3 -- cargo ok
check "a job without the option runs beside a device job" 0 "started" -- rc start h "$tmp/wt" ${tag}x $tag-beside -- cargo ok
check "that job finishes" 0 "exit 0" -- rc wait h $tag-beside 20s
check "the device job runs" 0 running -- rc status h $tag-dev1
check "stop ends the device job" 0 "stopped" -- rc stop h $tag-dev1
check "after stop the device is free again" 0 "started" -- rc start --device-serial SER2 h "$tmp/wt" ${tag}y $tag-dev4 -- cargo ok
check "that device job finishes" 0 "exit 0" -- rc wait h $tag-dev4 20s

# A daemon the job leaves behind must not keep the device lock: the job's cargo drops the lock's
# descriptor before it runs.
check "a job that leaves a daemon behind" 0 "started" -- rc start --device-serial SER3 h "$tmp/wt" $tag $tag-daemon -- cargo daemon
check "the daemon's job finishes" 0 "exit 0" -- rc wait h $tag-daemon 20s
check "the device is free although the daemon runs" 0 "started" -- rc start --device-serial SER3 h "$tmp/wt" $tag $tag-after-daemon -- cargo ok
check "the job after the daemon finishes" 0 "exit 0" -- rc wait h $tag-after-daemon 20s
[ -s "$tmp/daemon.pid" ] && kill "$(cat "$tmp/daemon.pid")" 2>/dev/null
unset FAKE_FLOCK_REAL REMOTE_CARGO_DEVICE_LOCK REMOTE_CARGO_DEVICE_WAIT FAKE_DF_AVAIL_KIB

# --admit and --quiet-window: concurrent slots with a slot, checkout and cache policy, an admission
# cap, projected disk and memory checks, and exclusion with --device-serial jobs and quiet windows.
# Lock, slot and conf paths are the test's own, and HOME is the test's home.
W=$tmp/home/Work
mkdir -p $W/mast-wt-build-a $W/mast-wt-build-b $W/mast-wt-build-c $W/mast-wt-build-d $W/mast-wt-build-e $W/mast-wt-build-f $W/mast-wt-build-g $W/other
export FAKE_FLOCK_REAL=1 REMOTE_CARGO_SLOT_PREFIX="$tmp/slot-" REMOTE_CARGO_QUIET_LOCK="$tmp/quiet.lock" \
    REMOTE_CARGO_ADMIT_LOCK="$tmp/admit.lock" REMOTE_CARGO_DEVICE_LOCK="$tmp/device2.lock" \
    REMOTE_CARGO_QUIET_WAIT=2 REMOTE_CARGO_DEVICE_WAIT=2 REMOTE_CARGO_MIN_MEM_KIB=1 REMOTE_CARGO_JOB_MEM_KIB=0
export FAKE_DF_AVAIL_KIB=$((100 * 1048576))
A="rc start --admit h"
check "--admit and --quiet-window together are a usage error" 2 "Usage" -- rc start --admit --quiet-window h $W/mast-wt-build-a a $tag-both -- cargo ok
check "--admit and --device-serial together are a usage error" 2 "Usage" -- rc start --admit --device-serial S h $W/mast-wt-build-a a $tag-both -- cargo ok
check "--device-serial twice is a usage error" 2 "Usage" -- rc start --device-serial S --device-serial T h $W/mast-wt-build-a a $tag-both -- cargo ok

# Resource policy: slot allowlist, checkout and cache mapping, incremental from the slot env on every slot.
check "an unlisted slot is refused" 1 "not one of" -- $A $W/mast-wt-build-g g $tag-badslot -- cargo ok
check "a slot in another slot's checkout is refused" 1 "must run in" -- $A $W/mast-wt-build-a b $tag-baddir -- cargo ok
check "a slot in an unrelated checkout is refused" 1 "must run in" -- $A $W/other a $tag-baddir2 -- cargo ok
mkdir -p $tmp/home/Work
echo 'CARGO_TARGET_DIR=$HOME/Work/mast-target-a' > $W/mast-slot-b.env
check "a slot env that points at another slot's cache is refused" 1 "must use CARGO_TARGET_DIR" -- $A $W/mast-wt-build-b b $tag-badtgt -- cargo ok
echo 'export CARGO_INCREMENTAL=1; export CARGO_TARGET_DIR=$HOME/Work/mast-target-b' > $W/mast-slot-b.env
[ ! -e "/tmp/$tag-badtgt.pid" ] && pass "a refused policy start leaves no pid file" || fail "a refused policy start left its pid file"
check "slot b runs admitted with its own cache" 0 "started" -- $A $W/mast-wt-build-b b $tag-inc -- cargo env
check "slot b takes CARGO_INCREMENTAL=1 from its env" 0 "INC=1 TGT=$W/mast-target-b" -- rc wait h $tag-inc 20s
check "slot a keeps its own incremental setting" 0 "started" -- $A $W/mast-wt-build-a a $tag-inca -- cargo env
check "slot a is not forced" 0 "INC= TGT=$W/mast-target-a" -- rc wait h $tag-inca 20s
echo 'export CARGO_TARGET_DIR=$HOME/Work/mast-target-b' > $W/mast-slot-b.env
check "slot b with an env that leaves it unset gets 0" 0 "started" -- $A $W/mast-wt-build-b b $tag-incu -- cargo env
check "unset incremental defaults to 0 outside slot a" 0 "INC=0 TGT=$W/mast-target-b" -- rc wait h $tag-incu 20s
rm -f $W/mast-slot-b.env
check "slot b with no env gets 0" 0 "started" -- env CARGO_INCREMENTAL=1 sh "$script" start --admit h $W/mast-wt-build-b b $tag-incn -- cargo env
check "no slot env keeps CARGO_INCREMENTAL=0" 0 "INC=0 TGT=$W/mast-target-b" -- rc wait h $tag-incn 20s
echo 'export CARGO_INCREMENTAL=1; export CARGO_TARGET_DIR=$HOME/Work/mast-target-b' > $W/mast-slot-b.env
check "an admitted slot with no job limit in its env gets 6" 0 "started" -- $A $W/mast-wt-build-b b $tag-jobs -- cargo jobs
check "the default job limits are applied" 0 "JOBS=6 NT=6 RT=6" -- rc wait h $tag-jobs 20s
check "a limit set by the caller is kept" 0 "started" -- env CARGO_BUILD_JOBS=3 sh "$script" start --admit h $W/mast-wt-build-b b $tag-jobs2 -- cargo jobs
check "the caller's limit is kept" 0 "JOBS=3 NT=6" -- rc wait h $tag-jobs2 20s
rm -f $W/mast-slot-b.env
check "a plain start keeps the old slot freedom" 0 "started" -- rc start h $W/other zz $tag-free -- cargo ok
check "that plain job finishes" 0 "exit 0" -- rc wait h $tag-free 20s

# Admission cap, aggregate disk and memory, and the serial rollback.
M="rc start --admit --owner macbook h"
check "five admitted jobs start side by side (1)" 0 "started $tag-ad1" -- $A $W/mast-wt-build-a a $tag-ad1 -- cargo sleep
check "five admitted jobs start side by side (2)" 0 "started $tag-ad2" -- $A $W/mast-wt-build-b b $tag-ad2 -- cargo sleep
check "five admitted jobs start side by side (3)" 0 "started $tag-ad3" -- $A $W/mast-wt-build-c c $tag-ad3 -- cargo sleep
check "five admitted jobs start side by side (4)" 0 "started $tag-ad8" -- $A $W/mast-wt-build-d d $tag-ad8 -- cargo sleep
check "five admitted jobs start side by side (5, slot e)" 0 "started $tag-ad9" -- $M $W/mast-wt-build-e e $tag-ad9 -- cargo sleep
check "slot f is outside the default slot list (D-73)" 1 "is not one of: a b c d e" -- $M $W/mast-wt-build-f f $tag-ad10 -- cargo sleep
check "retired slot f is refused even when the conf lists it" 1 "retired or unknown; only a b c d e exist" -- env REMOTE_CARGO_SLOTS="a b c d e f" sh "$script" start --admit --owner macbook h $W/mast-wt-build-f f $tag-ad10 -- cargo sleep
check "another job is refused at the cap (4 others running, limit 4)" 1 "limit 4" -- env REMOTE_CARGO_MAX_JOBS=4 sh "$script" start --admit h $W/mast-wt-build-a a $tag-ad4 -- cargo ok
check "a retired slot is refused even when the conf lists it" 1 "retired or unknown" -- env REMOTE_CARGO_SLOTS="a b c d e f g h" sh "$script" start --admit h $W/mast-wt-build-g g $tag-ad5 -- cargo ok
[ ! -e "/tmp/$tag-ad4.pid" ] && pass "a refused admission leaves no pid file" || fail "a refused admission left its pid file"
check "an occupied slot is refused" 1 "slot a busy" -- env REMOTE_CARGO_MAX_JOBS=9 sh "$script" start --admit h $W/mast-wt-build-a a $tag-ad5 -- cargo ok
check "a limit of one refuses a second job" 1 "limit 1" -- env REMOTE_CARGO_MAX_JOBS=1 sh "$script" start --admit h $W/mast-wt-build-b b $tag-ad6 -- cargo ok
check "a non-numeric limit is refused, not ignored" 1 "not a number" -- env REMOTE_CARGO_MAX_JOBS=lots sh "$script" start --admit h $W/mast-wt-build-b b $tag-ad7 -- cargo ok
check "a quiet window is refused while admitted jobs run" 1 "refused" -- rc start --quiet-window h $W/mast-wt-build-a a $tag-q0 -- cargo ok
check "a --device-serial start is refused while admitted jobs run" 1 "device SER busy" -- rc start --device-serial SER h $W/other zz $tag-dev0 -- cargo ok
check "a plain start still runs beside admitted jobs" 0 "started" -- rc start h $W/other zz $tag-plain -- cargo ok
check "the plain job finishes" 0 "exit 0" -- rc wait h $tag-plain 20s
for n in ad1 ad2 ad3 ad8 ad9; do check "stop $n" 0 "stopped" -- rc stop h $tag-$n; done

# Owner policy: the MacBook manages every desktop slot (a-f); any other owner is refused.
check "a laptop-owned start on a is refused" 1 "only --owner macbook" -- rc start --admit --owner laptop h $W/mast-wt-build-a a $tag-ow2 -- cargo ok
check "a laptop-owned start on e is refused" 1 "the laptop is retired" -- rc start --admit --owner laptop h $W/mast-wt-build-e e $tag-ow1 -- cargo ok
check "an other-owned start on d is refused" 1 "only --owner macbook" -- rc start --admit --owner desk h $W/mast-wt-build-d d $tag-ow3 -- cargo ok
check "an other-owned plain start is refused too" 1 "only --owner macbook" -- rc start --owner desk h $W/mast-wt-build-a a $tag-ow4 -- cargo ok
[ ! -e "/tmp/$tag-ow1.pid" ] && [ ! -e "/tmp/$tag-ow2.pid" ] && pass "a refused owner leaves no pid file" || fail "a refused owner left a pid file"
for s in a b c d e; do
    check "a macbook start on $s is admitted" 0 "started $tag-ows$s" -- $M $W/mast-wt-build-$s $s $tag-ows$s -- cargo ok
    check "the macbook job on $s finishes" 0 "exit 0" -- rc wait h $tag-ows$s 20s
    [ "$(cat /tmp/$tag-ows$s.owner)" = macbook ] && pass "the owner is recorded for a macbook job on $s" || fail "owner file for macbook on $s: $(cat /tmp/$tag-ows$s.owner 2>&1)"
done
check "a default start records the macbook owner" 0 "started $tag-ow8" -- $A $W/mast-wt-build-a a $tag-ow8 -- cargo ok
check "the default job finishes" 0 "exit 0" -- rc wait h $tag-ow8 20s
[ "$(cat /tmp/$tag-ow8.owner)" = macbook ] && pass "the default owner is macbook" || fail "owner file for default: $(cat /tmp/$tag-ow8.owner 2>&1)"
check "a default admitted start can use slot e" 0 "started $tag-ow-default-e" -- $A $W/mast-wt-build-e e $tag-ow-default-e -- cargo ok
check "the default admitted job on e finishes" 0 "exit 0" -- rc wait h $tag-ow-default-e 20s
check "a default plain start can use slot e" 0 "started $tag-ow-plain-e" -- rc start h $W/mast-wt-build-e e $tag-ow-plain-e -- cargo ok
check "the default plain job on e finishes" 0 "exit 0" -- rc wait h $tag-ow-plain-e 20s
check "a macbook start on an unlisted slot is refused" 1 "is not one of" -- rc start --admit --owner macbook h $W/mast-wt-build-g g $tag-ow9 -- cargo ok
check "--owner needs a value" 2 "Usage" -- rc start --owner

# The conf file: read for --admit and --quiet-window only, and malformed values are refused.
printf 'export REMOTE_CARGO_MAX_JOBS=oops\n' > $tmp/home/Work/mast-remote-cargo.conf
check "a malformed conf refuses an admitted start" 1 "not a number" -- $A $W/mast-wt-build-a a $tag-cf1 -- cargo ok
check "a malformed conf does not touch a plain start" 0 "started" -- rc start h $W/other zz $tag-cf2 -- cargo ok
check "that plain job finishes" 0 "exit 0" -- rc wait h $tag-cf2 20s
printf 'export REMOTE_CARGO_MAX_JOBS=(\n' > $tmp/home/Work/mast-remote-cargo.conf
check "a conf with a syntax error refuses the start" 1 "refused: cannot read" -- $A $W/mast-wt-build-a a $tag-cf5 -- cargo ok
[ ! -e "/tmp/$tag-cf5.pid" ] && pass "a refused start for a syntax-error conf leaves no pid file" || fail "a syntax-error conf left a pid file"
printf 'false\n' > $tmp/home/Work/mast-remote-cargo.conf
check "a conf with a failing command refuses the start" 1 "refused: cannot read ~/Work/mast-remote-cargo.conf" -- $A $W/mast-wt-build-a a $tag-cf6 -- cargo ok
[ ! -e "/tmp/$tag-cf6.pid" ] && pass "a refused start for a failing conf leaves no pid file" || fail "a failing conf left a pid file"
check "the name of a refused start can be used again" 1 "refused: cannot read" -- $A $W/mast-wt-build-a a $tag-cf6 -- cargo ok
printf 'export REMOTE_CARGO_MAX_JOBS=3\n' > $tmp/home/Work/mast-remote-cargo.conf
printf 'false\n' > $W/mast-slot-b.env
check "a slot env with a failing command refuses the start" 1 "infrastructure slot-env: cannot read the slot env" -- $A $W/mast-wt-build-b b $tag-cf7 -- cargo ok
[ ! -e "/tmp/$tag-cf7.pid" ] && pass "a refused start for a failing slot env leaves no pid file" || fail "a failing slot env left a pid file"
rm -f $W/mast-slot-b.env
check "a bad conf does not touch a plain start" 0 "started" -- rc start h $W/other zz $tag-cf8 -- cargo ok
check "that plain job finishes" 0 "exit 0" -- rc wait h $tag-cf8 20s
printf 'export REMOTE_CARGO_MAX_JOBS=1\n' > $tmp/home/Work/mast-remote-cargo.conf
check "the conf sets the serial rollback limit" 0 "started" -- $A $W/mast-wt-build-a a $tag-cf3 -- cargo sleep
check "the conf limit refuses a second admitted job" 1 "limit 1" -- $A $W/mast-wt-build-b b $tag-cf4 -- cargo ok
check "stop cf3" 0 "stopped" -- rc stop h $tag-cf3
rm -f $tmp/home/Work/mast-remote-cargo.conf

# Two launchers racing for the last place: exactly one starts.
rm -f $tmp/race1 $tmp/race2
env REMOTE_CARGO_MAX_JOBS=1 sh "$script" start --admit h $W/mast-wt-build-a a $tag-r1 -- cargo sleep > $tmp/race1 2>&1 &
env REMOTE_CARGO_MAX_JOBS=1 sh "$script" start --admit h $W/mast-wt-build-b b $tag-r2 -- cargo sleep > $tmp/race2 2>&1 &
wait $! ; wait
started=$(cat $tmp/race1 $tmp/race2 | grep -c '^started')
[ "$started" = 1 ] && pass "two racing launchers start exactly one job" || fail "racing launchers started $started jobs"
for n in r1 r2; do rc stop h $tag-$n > /dev/null 2>&1; done

# Projected disk and memory.
export FAKE_DF_AVAIL_KIB=$((30 * 1048576))
check "one running job reserves disk: admitted with a warning" 0 "below the 50 GiB" -- $A $W/mast-wt-build-a a $tag-dk1 -- cargo sleep
check "a second job starts" 0 "started" -- $A $W/mast-wt-build-b b $tag-dk2 -- cargo sleep
check "two running jobs reserve enough to refuse a third" 1 "below the 15 GiB floor" -- $A $W/mast-wt-build-c c $tag-dk3 -- cargo ok
for n in dk1 dk2; do check "stop $n" 0 "stopped" -- rc stop h $tag-$n; done
# The floor and the reservation follow the slot target's filesystem (symlinks followed), not $HOME.
mkdir -p "$tmp/alt/t-c" "$tmp/alt/t-d"
ln -s "$tmp/alt/t-c" $W/mast-target-c; ln -s "$tmp/alt/t-d" $W/mast-target-d
mkdir -p "$tmp/alt/t-e"; ln -s "$tmp/alt/t-e" $W/mast-target-e
export FAKE_DF_AVAIL_KIB=$((5 * 1048576)) FAKE_DF_ALT_DIR="$tmp/alt" FAKE_DF_ALT_AVAIL_KIB=$((30 * 1048576))
check "a slot target on a roomy filesystem is admitted although \$HOME is low" 0 "below the 50 GiB" -- $A $W/mast-wt-build-c c $tag-fs1 -- cargo sleep
check "a second job on the same filesystem still fits after its reservation" 0 "started" -- $A $W/mast-wt-build-d d $tag-fs2 -- cargo sleep
check "a third job on that filesystem is refused after two reservations" 1 "after reserving for 2 running job(s) on it" -- $A $W/mast-wt-build-e e $tag-fs3 -- cargo ok
rm -f $W/mast-target-e
export FAKE_DF_AVAIL_KIB=$((40 * 1048576))
check "jobs on the other filesystem reserve nothing against \$HOME (40 GiB, not 20)" 0 "40 GiB projected free" -- $A $W/mast-wt-build-a a $tag-fs4 -- cargo sleep
for n in fs1 fs2 fs4; do check "stop $n" 0 "stopped" -- rc stop h $tag-$n; done
# D-73: an overflow slot with a plain target dir on /home ($HOME here) is admitted when the build
# volume is short, and is measured on $HOME, not on the build volume.
rm -f $W/mast-target-d; mkdir -p $W/mast-target-d
export FAKE_DF_ALT_AVAIL_KIB=$((5 * 1048576))
check "a slot c target on a full build volume is refused" 1 "below the 15 GiB floor" -- $A $W/mast-wt-build-c c $tag-fs8 -- cargo ok
check "overflow slot d with its target on \$HOME is admitted" 0 "40 GiB projected free" -- $A $W/mast-wt-build-d d $tag-fs9 -- cargo sleep
check "stop fs9" 0 "stopped" -- rc stop h $tag-fs9
rm -rf $W/mast-target-d
# Fail closed: a dangling target link (unmounted disk) and a df failure are refused, not measured on $HOME.
ln -sfn "$tmp/nonexistent-mount/t-a" $W/mast-target-a
check "a target on an unmounted disk (dangling link) is refused" 1 "cannot resolve or measure" -- $A $W/mast-wt-build-a a $tag-fs5 -- cargo ok
rm -f $W/mast-target-a
check "a df failure is refused" 1 "cannot resolve or measure" -- env FAKE_DF_FAIL=1 sh "$script" start --admit h $W/mast-wt-build-a a $tag-fs7 -- cargo ok
rm -f $W/mast-target-c $W/mast-target-d
unset FAKE_DF_ALT_DIR FAKE_DF_ALT_AVAIL_KIB
export FAKE_DF_AVAIL_KIB=$((100 * 1048576))
# Admission below the planning target prunes the incoming slot's own build output first (a fake
# desktop-auto-prune.py records its arguments and deletes the marker, which frees FAKE_DF_FREED_KIB),
# then measures again: it admits when that is enough, and refuses only below the floor.
cat > "$tmp/fake-prune.py" <<'EOF'
import os, sys
with open(os.environ["FAKE_PRUNE_CALLS"], "a") as calls:
    calls.write(" ".join(sys.argv[1:]) + "\n")
if os.environ.get("FAKE_PRUNE_SLEEP_SLOT") and sys.argv[2] == os.environ["FAKE_PRUNE_SLEEP_SLOT"]:
    import time
    time.sleep(4)
if os.environ.get("FAKE_PRUNE_FREES") and "--admit" in sys.argv:
    try:
        os.unlink(os.environ["FAKE_DF_FREED_MARKER"])
    except FileNotFoundError:
        pass
EOF
export REMOTE_CARGO_PRUNE="$tmp/fake-prune.py" FAKE_PRUNE_CALLS="$tmp/prune.calls" FAKE_DF_FREED_MARKER="$tmp/freed-marker"
prune_case() { # prune_case <free GiB> <freed by the prune, GiB> <the prune frees: 1 or empty>
    rm -f "$FAKE_PRUNE_CALLS"; touch "$FAKE_DF_FREED_MARKER"
    FAKE_DF_AVAIL_KIB=$(($1 * 1048576)) FAKE_DF_FREED_KIB=$(($2 * 1048576)) FAKE_PRUNE_FREES=$3
    export FAKE_DF_AVAIL_KIB FAKE_DF_FREED_KIB FAKE_PRUNE_FREES
}
calls() { cat "$FAKE_PRUNE_CALLS" 2>/dev/null; }
prune_case 30 40 1
out=$($A $W/mast-wt-build-a a $tag-ap1 -- cargo ok 2>&1) && got=0 || got=$?
case $got:$out in (0:*"pruning slot a's own build output first"*"started $tag-ap1"*) pass "below the planning target, admission prunes the slot first, then starts" ;;
(*) fail "pruned admission: exit $got: $out" ;; esac
case $out in (*"warning: "*) fail "warned after a prune that freed enough: $out" ;;
(*) pass "no warning once the prune freed enough" ;; esac
case $(calls) in (*"--slot a --admit --goal-kib 52428800 --floor-kib 15728640"*) pass "the admission prune is for slot a, toward the planning target" ;;
(*) fail "admission prune arguments: $(calls)" ;; esac
check "the pruned start runs" 0 "exit 0" -- rc wait h $tag-ap1 20s
prune_case 10 25 1
check "below the floor, a prune that frees enough admits with the warning" 0 "35 GiB projected free" -- $A $W/mast-wt-build-a a $tag-ap2 -- cargo ok
check "that job runs" 0 "exit 0" -- rc wait h $tag-ap2 20s
prune_case 10 40 ""
check "below the floor, a prune that frees nothing refuses" 1 "below the 15 GiB floor (after pruning slot a's own build output)" -- $A $W/mast-wt-build-a a $tag-ap3 -- cargo ok
[ ! -e "/tmp/$tag-ap3.pid" ] && [ "$(cat "${REMOTE_CARGO_SLOT_PREFIX}a.job")" = "$tag-ap2" ] && pass "a refused pruned start leaves the slot as it was" || fail "a refused pruned start changed the slot"
prune_case 100 0 1
check "above the planning target, nothing is pruned" 0 "started" -- $A $W/mast-wt-build-a a $tag-ap4 -- cargo ok
check "that job runs too" 0 "exit 0" -- rc wait h $tag-ap4 20s
case $(calls) in (*--admit*) fail "pruned above the planning target: $(calls)" ;; (*) pass "no admission prune above the planning target" ;; esac
# The reservation counts in the goal and floor: with one job running on the same filesystem both grow by 10 GiB.
prune_case 100 0 ""
check "a running job for the reservation" 0 "started" -- $A $W/mast-wt-build-b b $tag-ap5 -- cargo sleep
prune_case 30 40 1
check "a pruned start beside it" 0 "started" -- $A $W/mast-wt-build-a a $tag-ap6 -- cargo ok
case $(calls) in (*"--slot a --admit --goal-kib 62914560 --floor-kib 26214400"*) pass "goal and floor include the running job's reservation" ;;
(*) fail "admission prune with a reservation: $(calls)" ;; esac
check "stop ap5" 0 "stopped" -- rc stop h $tag-ap5
check "ap6 finishes" 0 "exit 0" -- rc wait h $tag-ap6 20s
# While a start prunes its slot (slot and dir locks held, admission lock let go), a second start for
# that slot fails fast instead of waiting on the slot lock with the admission lock held, and a start
# for another slot is not held up.
prune_case 30 40 1
( FAKE_PRUNE_SLEEP_SLOT=a $A $W/mast-wt-build-a a $tag-pl1 -- cargo ok > "$tmp/pl1.out" 2>&1 ) &
pl1=$!
i=0; while [ ! -e "${REMOTE_CARGO_SLOT_PREFIX}a.pruning" ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
[ -e "${REMOTE_CARGO_SLOT_PREFIX}a.pruning" ] && pass "a pruning start marks its slot" || fail "no pruning marker"
t0=$(date +%s)
check "a second start for the pruning slot fails fast" 1 "slot a busy: start $tag-pl1 is pruning its build output" -- $A $W/mast-wt-build-a a $tag-pl2 -- cargo ok
[ $(($(date +%s) - t0)) -lt 3 ] && pass "it did not wait on the slot lock" || fail "the second start waited $(($(date +%s) - t0)) s"
check "a start for another slot meanwhile is admitted" 0 "started $tag-pl3" -- $A $W/mast-wt-build-b b $tag-pl3 -- cargo ok
wait "$pl1"
case $(cat "$tmp/pl1.out") in (*"started $tag-pl1"*) pass "the pruning start then starts" ;; (*) fail "pruning start: $(cat "$tmp/pl1.out")" ;; esac
[ ! -e "${REMOTE_CARGO_SLOT_PREFIX}a.pruning" ] && pass "the marker is gone once the start measured again" || fail "the pruning marker was left"
check "pl1 finishes" 0 "exit 0" -- rc wait h $tag-pl1 20s
check "pl3 finishes" 0 "exit 0" -- rc wait h $tag-pl3 20s
echo "$tag-gone 999999" > "${REMOTE_CARGO_SLOT_PREFIX}a.pruning"
prune_case 100 0 ""
check "a stale pruning marker (dead launcher) does not block" 0 "started" -- $A $W/mast-wt-build-a a $tag-pl4 -- cargo ok
check "pl4 finishes" 0 "exit 0" -- rc wait h $tag-pl4 20s
rm -f "${REMOTE_CARGO_SLOT_PREFIX}a.pruning"

# No prune script on the host: the start measures again and decides as before.
prune_case 10 40 1
check "without a prune script, below the floor is still refused" 1 "no prune script at" -- env REMOTE_CARGO_PRUNE=$tmp/nope.py sh "$script" start --admit h $W/mast-wt-build-a a $tag-ap7 -- cargo ok

# The end of an admitted job runs the job-end prune for its slot, after its exit marker; a plain
# start does not.
prune_case 100 0 ""
check "an admitted job for the job-end prune" 0 "started" -- $A $W/mast-wt-build-c c $tag-je1 -- cargo ok
check "it finishes" 0 "exit 0" -- rc wait h $tag-je1 20s
i=0; while ! grep -q -- "--job-end $tag-je1" "$FAKE_PRUNE_CALLS" 2>/dev/null && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
case $(calls) in (*"--slot c --job-end $tag-je1 --dir-lock $REMOTE_CARGO_DIR_LOCK_PREFIX"*) pass "the job-end prune runs for slot c and that job, with its checkout dir lock" ;;
(*) fail "job-end prune arguments: $(calls)" ;; esac
rm -f "$FAKE_PRUNE_CALLS"
check "a plain job" 0 "started" -- rc start h "$tmp/wt" $tag $tag-je2 -- cargo ok
check "the plain job finishes" 0 "exit 0" -- rc wait h $tag-je2 20s
sleep 1
case $(calls) in (*"$tag-je2"*) fail "a plain job ran the job-end prune" ;; (*) pass "a plain job runs no job-end prune" ;; esac
unset REMOTE_CARGO_PRUNE FAKE_PRUNE_FREES FAKE_DF_FREED_MARKER FAKE_DF_FREED_KIB
export FAKE_DF_AVAIL_KIB=$((100 * 1048576))

# sccache: every job gets SCCACHE_CACHE_SIZE 20G unless its slot env sets one.
check "a job for the sccache cap" 0 "started" -- $A $W/mast-wt-build-c c $tag-sc1 -- cargo sccache
check "the cap defaults to 20G" 0 "SCCACHE_CACHE_SIZE=20G" -- rc wait h $tag-sc1 20s
echo 'export SCCACHE_CACHE_SIZE=30G CARGO_TARGET_DIR=$HOME/Work/mast-target-c' > $W/mast-slot-c.env
check "a slot env with its own cap" 0 "started" -- $A $W/mast-wt-build-c c $tag-sc2 -- cargo sccache
check "the slot env's cap is kept" 0 "SCCACHE_CACHE_SIZE=30G" -- rc wait h $tag-sc2 20s
rm -f $W/mast-slot-c.env

# cargo clean in a slot whose target is a link: the build output goes, the link stays.
mkdir -p "$tmp/vol/mast-target-c/debug/deps"; echo x > "$tmp/vol/mast-target-c/debug/deps/libx.rlib"
ln -s "$tmp/vol/mast-target-c" $W/mast-target-c
check "cargo clean in a linked slot" 0 "started" -- env FAKE_CLEAN_TARGET=1 sh "$script" start --admit h $W/mast-wt-build-c c $tag-cl1 -- cargo clean
check "cargo clean ran against the resolved directory" 0 "CLEANED=$tmp/vol/mast-target-c" -- rc wait h $tag-cl1 20s
[ -L $W/mast-target-c ] && [ "$(readlink $W/mast-target-c)" = "$tmp/vol/mast-target-c" ] && pass "the slot target link survives cargo clean" || fail "cargo clean removed the slot target link"
[ -d "$tmp/vol/mast-target-c" ] && [ ! -e "$tmp/vol/mast-target-c/debug" ] && pass "the target is emptied and made again" || fail "the target was not emptied: $(ls -A "$tmp/vol/mast-target-c" 2>&1)"
echo x > "$tmp/vol/mast-target-c/keep"
check "cargo +toolchain --option clean in a linked slot" 0 "started" -- $A $W/mast-wt-build-c c $tag-cl2 -- cargo +nightly --locked clean
check "that clean ran against the resolved directory too" 0 "CLEANED=$tmp/vol/mast-target-c" -- rc wait h $tag-cl2 20s
[ -L $W/mast-target-c ] && [ -d "$tmp/vol/mast-target-c" ] && [ ! -e "$tmp/vol/mast-target-c/keep" ] && pass "the link survives that clean too" || fail "the +toolchain clean lost the link or kept the output"
check "a job that removes the link some other way" 0 "started" -- $A $W/mast-wt-build-c c $tag-cl3 -- cargo rmlink
check "that job finishes" 0 "exit 0" -- rc wait h $tag-cl3 20s
[ -L $W/mast-target-c ] && [ "$(readlink $W/mast-target-c)" = "$tmp/vol/mast-target-c" ] && pass "the runner restores a removed slot target link" || fail "the removed link was not restored"
grep -q "restored the slot target link" /tmp/$tag-cl3.log && pass "the restore is in the job log" || fail "no restore note in the job log"
check "a non-clean job in a linked slot" 0 "started" -- $A $W/mast-wt-build-c c $tag-cl4 -- cargo env
check "keeps the link path as its target" 0 "TGT=$W/mast-target-c" -- rc wait h $tag-cl4 20s
rm -f $W/mast-target-c

# The same two prunes with the real desktop-auto-prune.py, on a throwaway volume dir (its real free
# space, a few GiB on the test machine, is under every trigger and floor; the fake df still decides
# admission). Only build output in that slot's target goes.
export REMOTE_CARGO_PRUNE="$here/../desktop-auto-prune.py" MAST_PRUNE_HOME="$tmp/home" MAST_PRUNE_ROOT="$tmp/pvol" \
    MAST_PRUNE_HOME_ROOT="$tmp/no-home" MAST_PRUNE_LOG="$tmp/pvol/prune.log" MAST_PRUNE_RUN_LOCK="$tmp/prune-run.lock"
mkdir -p "$tmp/no-home"
real_target() { # real_target <slot>: a target with debug/ (and its incremental/) plus ui-flow output
    rm -rf "$tmp/pvol/mast-target-$1"; rm -f "$W/mast-target-$1"
    mkdir -p "$tmp/pvol/mast-target-$1/debug/incremental/x" "$tmp/pvol/mast-target-$1/debug/deps" "$tmp/pvol/mast-target-$1/ui-flow"
    touch "$tmp/pvol/mast-target-$1/debug/.cargo-lock" "$tmp/pvol/mast-target-$1/debug/deps/liba-0123456789abcdef.rlib" \
        "$tmp/pvol/mast-target-$1/ui-flow/shot.png" "$tmp/pvol/mast-target-$1/debug/incremental/x/y"
    ln -s "$tmp/pvol/mast-target-$1" "$W/mast-target-$1"
}
real_target c
# (A job of a second: the launcher keeps the checkout dir lock until it sees the runner start, and a
# job-end prune that finds it held skips.)
check "an admitted job with the real job-end prune" 0 "started" -- $A $W/mast-wt-build-c c $tag-rp1 -- cargo pause 1
check "it finishes" 0 "exit 0" -- rc wait h $tag-rp1 20s
# The log is written last, after the deletion outside the lock: wait for it.
i=0; while ! grep -q "job-end $tag-rp1.*: free" "$tmp/pvol/prune.log" 2>/dev/null && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
# (debug/ itself goes too when the test volume is below the 25 GiB critical level.)
[ ! -e "$tmp/pvol/mast-target-c/debug/incremental" ] \
    && [ -e "$tmp/pvol/mast-target-c/ui-flow/shot.png" ] && [ -L "$W/mast-target-c" ] \
    && pass "the job-end prune deleted the slot's incremental cache and kept ui-flow and the link" \
    || fail "job-end prune: $(ls -R "$tmp/pvol/mast-target-c" 2>&1 | head -20); log: $(cat "$tmp/pvol/prune.log" 2>&1)"
grep -q "\[job-end $tag-rp1\] slot c: deleted debug/incremental/" "$tmp/pvol/prune.log" && pass "the job-end prune is in the prune log" || fail "no job-end line in the prune log: $(cat "$tmp/pvol/prune.log")"
real_target a
export FAKE_DF_AVAIL_KIB=$((30 * 1048576))
check "a start below the planning target with the real prune" 0 "pruning slot a's own build output first" -- $A $W/mast-wt-build-a a $tag-rp2 -- cargo ok
check "that start runs" 0 "exit 0" -- rc wait h $tag-rp2 20s
# The real volume is below the (raw) floor too, so debug/ goes; ui-flow output and the link stay.
[ ! -e "$tmp/pvol/mast-target-a/debug" ] && [ -e "$tmp/pvol/mast-target-a/ui-flow/shot.png" ] && [ -L "$W/mast-target-a" ] \
    && pass "the admission prune deleted slot a's build output and nothing else" \
    || fail "admission prune: $(ls -R "$tmp/pvol/mast-target-a" 2>&1 | head -20); log: $(cat "$tmp/pvol/prune.log" 2>&1)"
grep -q "\[admit\] slot a: deleted debug/" "$tmp/pvol/prune.log" && pass "the admission prune is in the prune log" || fail "no admission line in the prune log"
rm -f "$W/mast-target-a" "$W/mast-target-c"
unset REMOTE_CARGO_PRUNE MAST_PRUNE_HOME MAST_PRUNE_ROOT MAST_PRUNE_HOME_ROOT MAST_PRUNE_LOG MAST_PRUNE_RUN_LOCK
export FAKE_DF_AVAIL_KIB=$((100 * 1048576))

if [ -r /proc/meminfo ]; then
    check "low memory is refused" 1 "MemAvailable" -- env REMOTE_CARGO_MIN_MEM_KIB=999999999999 sh "$script" start --admit h $W/mast-wt-build-a a $tag-mem -- cargo ok
fi

check "a missing MemAvailable warns and skips the memory check" 0 "cannot read MemAvailable" -- env REMOTE_CARGO_MEMINFO=$tmp/no-meminfo sh "$script" start --admit h $W/mast-wt-build-a a $tag-nomem -- cargo ok
check "that job finishes" 0 "exit 0" -- rc wait h $tag-nomem 20s
# D-112: the default memory reservation is 1 GiB per running job (was 2 GiB). With one job running
# and a 4 GiB floor, 5.5 GiB available is admitted (4.5 GiB after the hold); a 2 GiB hold would refuse it.
printf 'MemTotal: 33554432 kB\nMemAvailable: 5767168 kB\n' > $tmp/meminfo-5.5g
check "a running job for the reservation check" 0 "started $tag-jm1" -- $A $W/mast-wt-build-b b $tag-jm1 -- cargo sleep
check "the default 1 GiB per-job hold admits 5.5 GiB with one job running" 0 "started $tag-jm2" -- env -u REMOTE_CARGO_JOB_MEM_KIB REMOTE_CARGO_MIN_MEM_KIB=4194304 REMOTE_CARGO_MEMINFO=$tmp/meminfo-5.5g sh "$script" start --admit h $W/mast-wt-build-c c $tag-jm2 -- cargo ok
check "that job finishes" 0 "exit 0" -- rc wait h $tag-jm2 20s
check "a 2 GiB hold (the old default) refuses it" 1 "2048 MiB reserved for 1 running job(s)" -- env REMOTE_CARGO_JOB_MEM_KIB=2097152 REMOTE_CARGO_MIN_MEM_KIB=4194304 REMOTE_CARGO_MEMINFO=$tmp/meminfo-5.5g sh "$script" start --admit h $W/mast-wt-build-c c $tag-jm3 -- cargo ok
printf 'MemTotal: 33554432 kB\nMemAvailable: 4718592 kB\n' > $tmp/meminfo-4.5g
check "the default hold still refuses 4.5 GiB with one job running" 1 "1024 MiB reserved for 1 running job(s)" -- env -u REMOTE_CARGO_JOB_MEM_KIB REMOTE_CARGO_MIN_MEM_KIB=4194304 REMOTE_CARGO_MEMINFO=$tmp/meminfo-4.5g sh "$script" start --admit h $W/mast-wt-build-c c $tag-jm4 -- cargo ok
check "stop jm1" 0 "stopped" -- rc stop h $tag-jm1

# A quiet window excludes every kind of start, and every kind of start excludes a window.
check "a quiet window starts on an idle host" 0 "started $tag-q1" -- rc start --quiet-window h $W/mast-wt-build-a a $tag-q1 -- cargo sleep
check "an admitted start is kept out of the window" 1 "($tag-q1)" -- $A $W/mast-wt-build-b b $tag-q2 -- cargo ok
check "a plain start is kept out of the window" 1 "quiet window is open ($tag-q1)" -- rc start h $W/other zz $tag-q2b -- cargo ok
check "a --device-serial start is kept out of the window" 1 "device SER busy" -- rc start --device-serial SER h $W/other zz $tag-q2c -- cargo ok
check "a second window is refused" 1 "refused" -- rc start --quiet-window h $W/mast-wt-build-b b $tag-q3 -- cargo ok
check "stop ends the window" 0 "stopped" -- rc stop h $tag-q1
check "an admitted job starts after the window" 0 "started" -- $A $W/mast-wt-build-b b $tag-q4 -- cargo ok
check "that job finishes" 0 "exit 0" -- rc wait h $tag-q4 20s
check "a plain job holds the shared lock: a window is refused" 0 "started" -- rc start h $W/other zz $tag-q5 -- cargo sleep
check "the window is refused while a plain job runs" 1 "refused" -- rc start --quiet-window h $W/mast-wt-build-a a $tag-q6 -- cargo ok
check "stop the plain job" 0 "stopped" -- rc stop h $tag-q5
check "a --device-serial job holds the shared lock too" 0 "started" -- rc start --device-serial SER h $W/other zz $tag-q7 -- cargo sleep
check "the window is refused while a serial job runs" 1 "refused" -- rc start --quiet-window h $W/mast-wt-build-a a $tag-q8 -- cargo ok
check "stop the serial job" 0 "stopped" -- rc stop h $tag-q7
check "the window can be taken again once jobs finish" 0 "started" -- rc start --quiet-window h $W/mast-wt-build-a a $tag-q9 -- cargo ok
check "the window job finishes" 0 "exit 0" -- rc wait h $tag-q9 20s
unset FAKE_FLOCK_REAL REMOTE_CARGO_SLOT_PREFIX REMOTE_CARGO_QUIET_LOCK REMOTE_CARGO_ADMIT_LOCK REMOTE_CARGO_DEVICE_LOCK REMOTE_CARGO_QUIET_WAIT REMOTE_CARGO_DEVICE_WAIT REMOTE_CARGO_MIN_MEM_KIB REMOTE_CARGO_JOB_MEM_KIB FAKE_DF_AVAIL_KIB

# --checkout: the slot checkout moves only inside the start, under the slot lock, while the slot is idle.
export FAKE_FLOCK_REAL=1 REMOTE_CARGO_SLOT_PREFIX="$tmp/co-slot-" REMOTE_CARGO_QUIET_LOCK="$tmp/co-quiet.lock" \
    REMOTE_CARGO_ADMIT_LOCK="$tmp/co-admit.lock" REMOTE_CARGO_DEVICE_LOCK="$tmp/co-device.lock" REMOTE_CARGO_MIN_MEM_KIB=1
G() { git -c user.name=t -c user.email=t@example.com -C "$HOME/Work/repo" "$@"; }
mkdir -p "$HOME/Work/repo"
G init -q; G commit -q --allow-empty -m one; one=$(G rev-parse HEAD); G commit -q --allow-empty -m two; two=$(G rev-parse HEAD)
rm -rf "$HOME/Work/mast-wt-build-a" "$HOME/Work/mast-slot-a.env"
head_of() { git -C "$HOME/Work/mast-wt-build-a" rev-parse HEAD; }
co() { # co <sha> <name> <cargo args...>
    cosha=$1 coname=$2
    shift 2
    rc start --admit --checkout Work/repo "$cosha" Work/mast-target-a 1 h Work/mast-wt-build-a a "$coname" -- cargo "$@"
}
check "an admitted start creates the missing slot checkout" 0 "started" -- co "$one" $tag-co1 sleep
[ "$(head_of)" = "$one" ] && pass "the checkout is at the job's commit" || fail "the checkout is not at the job's commit"
check "another owner's start is refused while the slot's job runs" 1 "slot a busy" -- co "$two" $tag-co2 ok
[ "$(head_of)" = "$one" ] && pass "a refused start did not move the checkout" || fail "a refused start moved the checkout"
[ ! -e "/tmp/$tag-co2.pid" ] && pass "a busy refusal leaves no pid file" || fail "a busy refusal left a pid file"
check "fence reports a running job as started" 0 started -- rc fence h $tag-co1
check "the fence left the running job alone" 0 running -- rc status h $tag-co1
check "stop co1" 0 "stopped" -- rc stop h $tag-co1
check "fence reports a finished job's exit" 0 "exit 143" -- rc fence h $tag-co1
check "an idle slot moves to the next commit" 0 "started" -- co "$two" $tag-co3 env
check "wait co3" 0 "INC=1 TGT=$HOME/Work/mast-target-a" -- rc wait h $tag-co3 20s
[ "$(head_of)" = "$two" ] && pass "the idle slot moved" || fail "the idle slot did not move"
check "a commit the host does not have is refused" 1 "is not on this host" -- co 0123456789012345678901234567890123456789 $tag-co4 ok
[ ! -e "/tmp/$tag-co4.pid" ] && pass "a failed checkout leaves no pid file" || fail "a failed checkout left a pid file"
check "fence before the start arrives" 0 fenced -- rc fence h $tag-co5
check "a fence is repeatable" 0 fenced -- rc fence h $tag-co5
check "a fenced start that arrives late is refused" 1 "name in use" -- co "$one" $tag-co5 ok
[ "$(head_of)" = "$two" ] && pass "a fenced start did not move the checkout" || fail "a fenced start moved the checkout"
# An interrupted checkout at the same commit is repaired, not built as it is.
G checkout -q -B main "$two"; echo clean > "$HOME/Work/repo/tracked"; G add tracked; G commit -q -m tracked; three=$(G rev-parse HEAD)
check "start the commit with a tracked file" 0 "started" -- co "$three" $tag-co8 ok
check "wait co8" 0 "exit 0" -- rc wait h $tag-co8 20s
echo half-written > "$HOME/Work/mast-wt-build-a/tracked"
check "the same commit starts again" 0 "started" -- co "$three" $tag-co9 ok
check "wait co9" 0 "exit 0" -- rc wait h $tag-co9 20s
[ "$(cat "$HOME/Work/mast-wt-build-a/tracked")" = clean ] && pass "the tracked file was restored" || fail "a half-written file was built"

# A launcher killed during its checkout leaves git running: git keeps the slot lock until it ends.
REAL_GIT=$(command -v git)
export REAL_GIT
cat > "$tmp/bin/git" <<'EOF'
#!/bin/sh
case " $* " in
*" checkout "*) if [ -e "$FAKE_CARGO_DIR/git-hold" ]; then
    : > "$FAKE_CARGO_DIR/git-running"
    while [ -e "$FAKE_CARGO_DIR/git-hold" ]; do sleep 0.1; done
fi ;;
esac
exec "$REAL_GIT" "$@"
EOF
chmod +x "$tmp/bin/git"
: > "$tmp/git-hold"
co "$one" $tag-orphan ok > "$tmp/orphan.out" 2>&1 &
orphan_client=$!
i=0
while [ ! -e "$tmp/git-running" ] && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
[ -e "$tmp/git-running" ] && pass "the checkout is in progress" || fail "the checkout never started: $(cat "$tmp/orphan.out")"
kill -KILL "$(cat "/tmp/$tag-orphan.pid")"
wait "$orphan_client" 2>/dev/null
check "the orphaned git still holds the slot lock" 1 "slot a lock timeout" -- co "$three" $tag-after-orphan ok
rm -f "$tmp/git-hold"
sleep 1
check "once git ends the slot can start" 0 "started" -- co "$three" $tag-after-orphan2 ok
check "wait after the orphan" 0 "exit 0" -- rc wait h $tag-after-orphan2 20s
[ "$(head_of)" = "$three" ] && [ "$(cat "$HOME/Work/mast-wt-build-a/tracked")" = clean ] \
    && pass "the next job built its own tree" || fail "the orphan changed the next job's tree"
rm -f "$tmp/bin/git"

# select counts after the checkout, under the slot lock, and never moves a busy slot's tree.
sel() { rc select --checkout Work/repo "$1" Work/mast-target-a 1 h Work/mast-wt-build-a a - -- cargo list; }
check "select checks out the commit before counting" 0 "selected 3" -- sel "$one"
[ "$(head_of)" = "$one" ] && pass "select moved the idle slot to the commit" || fail "select did not check out the commit"
check "start a job on the slot" 0 "started" -- co "$three" $tag-sel1 sleep
check "select refuses to move a busy slot" 1 "slot a busy" -- sel "$one"
[ "$(head_of)" = "$three" ] && pass "a refused select left the busy tree alone" || fail "select moved a busy slot"
check "stop the busy job" 0 "stopped" -- rc stop h $tag-sel1
check "select refuses a commit the host lacks" 1 "is not on this host" -- sel 0123456789012345678901234567890123456789

# Checkout guard: while a job runs, its slot checkout cannot be moved by hand or under another slot
# name, a move that gets through anyway stops the job with a clear result, and every move is named.
WT=$HOME/Work/mast-wt-build-a
gfile=$(git -C "$WT" rev-parse --absolute-git-dir)/index.lock
check "start a guarded job" 0 "started" -- co "$one" $tag-g1 sleep
grep -q "^remote-cargo $tag-g1 slot=a owner=macbook since=" "$gfile" && pass "the running job holds the checkout guard" \
    || fail "no guard for the running job: $(cat "$gfile" 2>&1)"
check "the start receipt names the guard" 0 "start.guard=$gfile" -- rc receipt h $tag-g1
out=$(git -C "$WT" checkout -q --detach "$two" 2>&1) && fail "a raw checkout moved a running job's checkout" \
    || case $out in (*index.lock*) pass "a raw checkout is refused while the job runs" ;; (*) fail "a raw checkout failed oddly: $out" ;; esac
git -C "$WT" reset -q --hard "$two" > /dev/null 2>&1 && fail "a raw reset --hard moved a running job's checkout" \
    || pass "a raw reset --hard is refused while the job runs"
git -C "$WT" switch -q --detach "$two" > /dev/null 2>&1 && fail "a raw switch moved a running job's checkout" \
    || pass "a raw switch is refused while the job runs"
[ "$(head_of)" = "$one" ] && pass "the running job's checkout did not move" || fail "the running job's checkout moved"
git -C "$WT" status --porcelain > /dev/null 2>&1 && pass "git status still works in a guarded checkout" || fail "the guard broke git status"
for ro in "rev-parse HEAD" "rev-parse --short=12 HEAD" "describe --always --dirty" "diff --quiet HEAD" "diff --stat" "ls-files" "log -1 --format=%H" "symbolic-ref --quiet HEAD" "show --stat HEAD"; do
    out=$(git -C "$WT" $ro 2>&1); rc_ro=$?
    case $out in *index.lock*) fail "read-only git $ro hit the guard: $out" ;; *) [ $rc_ro -le 1 ] && pass "read-only git $ro works under the guard" || fail "read-only git $ro failed ($rc_ro): $out" ;; esac
done
check "a select under another slot name cannot move it" 1 "held by running job $tag-g1" -- \
    rc select --checkout Work/repo "$two" Work/mast-target-a 1 h Work/mast-wt-build-a z - -- cargo list
check "a plain start under another slot name cannot move it" 1 "held by running job $tag-g1" -- \
    rc start --checkout Work/repo "$two" Work/mast-target-a 1 h Work/mast-wt-build-a z $tag-g2 -- cargo ok
check "a plain start without a checkout cannot share it" 1 "held by running job $tag-g1" -- \
    rc start h "$WT" z $tag-g3 -- cargo ok
[ "$(head_of)" = "$one" ] && pass "the aliased starts did not move the checkout" || fail "an aliased start moved the checkout"
check "the guarded job still runs" 0 running -- rc status h $tag-g1
check "stop the guarded job" 0 "stopped" -- rc stop h $tag-g1
[ ! -e "$gfile" ] && pass "a stopped job releases its guard" || fail "a stopped job left its guard: $(cat "$gfile")"
check "an untouched job's receipt says so" 0 "done.checkout=unchanged" -- rc receipt h $tag-g1
git -C "$WT" reflog -1 --format=%gs | grep -q "^remote-cargo start $tag-g1 slot=a: moving from " \
    && pass "the reflog names the job that moved the checkout" || fail "unnamed reflog entry: $(git -C "$WT" reflog -1 --format=%gs)"
grep -q "slot=a dir=$WT from=.* to=$one job=$tag-g1 via=start" "$HOME/Work/mast-slot-checkouts.log" \
    && pass "the checkout log attributes the move" || fail "no checkout log line for $tag-g1"

# A move that gets through (reset --soft, update-ref: no index lock) is caught by the watcher.
export REMOTE_CARGO_WATCH_SECS=1
check "start a job to move under" 0 "started" -- co "$one" $tag-mv1 sleep
git -C "$WT" reset -q --soft "$two"
check "the watcher stops a job whose checkout moved" 1 "infrastructure slot-moved" -- rc wait h $tag-mv1 20s
check "wait shows the move" 1 "slot checkout changed mid-job (was $one, now $two)" -- rc wait h $tag-mv1 5s
check "the receipt records the move" 0 "done.checkout=moved" -- rc receipt h $tag-mv1
check "the receipt keeps the cargo exit" 0 "done.cargo_exit=143" -- rc receipt h $tag-mv1
check "the receipt names the move" 0 "done.moved_by=reset: moving to $two" -- rc receipt h $tag-mv1
grep -q "reset: moving to $two" "/tmp/$tag-mv1.moved" && pass "the move report lists the reflog entry" \
    || fail "the move report misses the reflog entry: $(cat "/tmp/$tag-mv1.moved")"
[ ! -e "$gfile" ] && pass "a moved job releases its guard" || fail "a moved job left its guard"
kill -KILL "$(cat "$tmp/sleep.pid")" 2>/dev/null
# A move back to the same commit during the job is still a move; the end check catches it too.
export REMOTE_CARGO_WATCH_SECS=1000
check "start a job that rewrites HEAD to the same commit" 0 "started" -- co "$two" $tag-mv2 movehead "$one" "$two"
check "the end check fails it" 1 "infrastructure slot-moved" -- rc wait h $tag-mv2 20s
check "it reports was and now" 0 "slot checkout changed mid-job (was $two, now $two)" -- cat /tmp/$tag-mv2.log
check "the receipt keeps cargo's own exit" 0 "done.cargo_exit=0" -- rc receipt h $tag-mv2
check "the receipt names the last move" 0 "done.moved_by=by hand" -- rc receipt h $tag-mv2
unset REMOTE_CARGO_WATCH_SECS
check "audit marks the move remote-cargo did not make" 0 "! HEAD@" -- rc audit h Work/mast-wt-build-a a 5
check "audit shows remote-cargo moves" 0 "  HEAD@" -- rc audit h Work/mast-wt-build-a a 10
check "audit shows the checkout log" 0 "job=$tag-mv2 via=start" -- rc audit h Work/mast-wt-build-a a 10
check "audit shows an idle slot unguarded" 0 "guard: none" -- rc audit h Work/mast-wt-build-a a 5

# A guard left by a job that died is cleared by the next start; a lock git holds is not touched.
check "start a job to lose with its guard" 0 "started" -- co "$two" $tag-gl sleep
sleep 1
kill -KILL "$(cat "/tmp/$tag-gl.pid")"; kill -KILL "$(cat "$tmp/sleep.pid")" 2>/dev/null
sleep 1
[ -e "$gfile" ] && pass "a killed runner leaves its guard" || fail "the killed runner's guard vanished"
check "the next start clears a dead job's guard" 0 "started" -- co "$three" $tag-gl2 ok
check "wait gl2" 0 "exit 0" -- rc wait h $tag-gl2 20s
grep -q "stale-guard-cleared dir=$WT job=$tag-gl" "$HOME/Work/mast-slot-checkouts.log" \
    && pass "the cleared guard is logged" || fail "the cleared guard is not logged"
: > "$gfile"
check "a lock git holds refuses the start" 1 "a git operation holds $gfile" -- co "$one" $tag-gl3 ok
[ -e "$gfile" ] && pass "git's own lock is left alone" || fail "a foreign index.lock was removed"
[ ! -e "/tmp/$tag-gl3.pid" ] && pass "a guard refusal leaves no pid file" || fail "a guard refusal left a pid file"
rm -f "$gfile"
check "a job outside a linked worktree is unwatched" 0 "done.checkout=unwatched" -- rc receipt h $tag-ok

# Two slot names on one directory. The directory lock keeps a second name out while a start is between
# its checkout and its guard; a start whose checkout was moved there anyway fails, never building the
# wrong commit; and real concurrent starts under both names only ever run their own commit.
dl="$REMOTE_CARGO_DIR_LOCK_PREFIX$(printf %s "$(cd "$WT" && pwd -P)" | cksum | cut -d" " -f1).lock"
( exec 4> "$dl"; "$REAL_FLOCK" 4; sleep 3 ) &
dlp=$!
sleep 0.5
before=$(head_of)
export REMOTE_CARGO_DIR_LOCK_WAIT=1
check "a start under another slot name waits out the directory lock" 1 "slot z lock timeout: another slot name is starting in $WT" -- \
    rc start --checkout Work/repo "$one" Work/mast-target-a 1 h Work/mast-wt-build-a z $tag-al1 -- cargo ok
check "so does a select under another slot name" 1 "lock timeout: another slot name is starting in $WT" -- \
    rc select --checkout Work/repo "$one" Work/mast-target-a 1 h Work/mast-wt-build-a z - -- cargo list
unset REMOTE_CARGO_DIR_LOCK_WAIT
[ "$(head_of)" = "$before" ] && pass "neither moved the checkout" || fail "a start under another name moved a locked checkout"
wait "$dlp"
mkdir -p "$tmp/gitmove"
realgit=$(command -v git)
cat > "$tmp/gitmove/git" <<EOF
#!/bin/sh
# git, then (once the slot checkout is done) the move a racing start under another slot name would make.
"$realgit" "\$@"; r=\$?
case " \$* " in (*" checkout --detach --force "*) [ -z "\${RC_TEST_MOVE_TO:-}" ] || "$realgit" -C "\$RC_TEST_MOVE_DIR" update-ref -m "alias z" --no-deref HEAD "\$RC_TEST_MOVE_TO" ;; esac
exit \$r
EOF
chmod +x "$tmp/gitmove/git"
savepath=$PATH
PATH="$tmp/gitmove:$PATH" RC_TEST_MOVE_TO=$one RC_TEST_MOVE_DIR=$WT
export PATH RC_TEST_MOVE_TO RC_TEST_MOVE_DIR
check "a start whose checkout moved before its guard fails" 1 "infrastructure slot-checkout-mismatch: slot checkout $WT not at requested sha (want $two, have $one)" -- co "$two" $tag-al2 ok
PATH=$savepath; export PATH; unset RC_TEST_MOVE_TO RC_TEST_MOVE_DIR
[ ! -e "/tmp/$tag-al2.pid" ] && [ ! -e "/tmp/$tag-al2.log" ] && pass "the wrong-commit job never ran" || fail "the wrong-commit job ran"
[ ! -e "$gfile" ] && pass "the failed start released its guard" || fail "the failed start kept its guard"
check "select refuses a listing whose checkout moved under it" 1 "the checkout moved during the listing: slot checkout $WT not at requested sha (want $two, have $one)" -- \
    rc select --checkout Work/repo "$two" Work/mast-target-a 1 h Work/mast-wt-build-a a - -- cargo movelist "$one"
raced=0
for i in 1 2 3 4 5 6; do
    if [ $((i % 2)) = 1 ]; then sa=$one sz=$two; else sa=$two sz=$one; fi
    co "$sa" $tag-r$i-a ok > "$tmp/race-a" 2>&1 &
    rc start --checkout Work/repo "$sz" Work/mast-target-a 1 h Work/mast-wt-build-a z $tag-r$i-z -- cargo ok > "$tmp/race-z" 2>&1 &
    wait
    for j in a z; do
        if [ $j = a ]; then want=$sa; else want=$sz; fi
        case $(cat "$tmp/race-$j") in
        (started*)
            raced=$((raced + 1))
            rc wait h $tag-r$i-$j 20s > /dev/null 2>&1
            r=$(rc receipt h $tag-r$i-$j 2>&1)
            case $r in (*"start.sha=$want"*"done.head_start=$want"*"done.checkout=unchanged"*) pass "race $i: $j ran its own commit" ;;
            (*) fail "race $i: $j ran with the wrong commit: $r" ;; esac ;;
        (*"busy"* | *"lock timeout"* | *"held by running job"*) pass "race $i: $j was refused cleanly" ;;
        (*) fail "race $i: $j failed oddly: $(cat "$tmp/race-$j")" ;;
        esac
    done
done
[ "$raced" -ge 6 ] && pass "the races ran $raced jobs" || fail "only $raced race jobs ran"

# A runner killed with SIGKILL cannot stop its watcher; the watcher sees the runner gone and leaves.
export REMOTE_CARGO_WATCH_SECS=1
check "start a job whose runner will be killed" 0 "started" -- co "$one" $tag-ow sleep
sleep 1
rp=$(cat "/tmp/$tag-ow.pid")
kids=$(ps -o pid= --ppid "$rp")
[ -n "$kids" ] && pass "the runner has a watcher" || fail "the runner has no children"
kill -KILL "$rp"; kill -KILL "$(cat "$tmp/sleep.pid")" 2>/dev/null
sleep 4
left=
for k in $kids; do if kill -0 "$k" 2>/dev/null; then left="$left $k"; fi; done
[ -z "$left" ] && pass "the watcher exits once its runner is gone" || { fail "an orphan watcher still runs:$left"; kill $left 2>/dev/null; }
unset REMOTE_CARGO_WATCH_SECS

# git clean takes no index lock, so the guard cannot stop it: the end check reports removed untracked files.
echo stray > "$WT/stray-at-start"
check "start a job that runs git clean in its checkout" 0 "started" -- co "$one" $tag-cl clean
check "the end check fails a cleaned checkout" 1 "infrastructure slot-moved" -- rc wait h $tag-cl 20s
check "the log names the removed file" 0 "stray-at-start" -- cat "/tmp/$tag-cl.log"
check "the receipt says what moved" 0 "done.moved_by=untracked files removed (git clean or another tool)" -- rc receipt h $tag-cl
check "and keeps cargo's exit" 0 "done.cargo_exit=0" -- rc receipt h $tag-cl
check "a job that only adds untracked files is fine" 0 "started" -- co "$one" $tag-ut untracked
check "wait ut" 0 "exit 0" -- rc wait h $tag-ut 20s
check "its receipt says unchanged" 0 "done.checkout=unchanged" -- rc receipt h $tag-ut
rm -f "$WT/made-by-the-job"

check "--checkout refuses a path outside HOME" 2 "Usage" -- rc start --checkout ../repo "$one" t 0 h wt a $tag-co6 -- cargo ok
check "--checkout refuses an option-like commit" 2 "Usage" -- rc start --checkout Work/repo --force t 0 h wt a $tag-co7 -- cargo ok
unset FAKE_FLOCK_REAL REMOTE_CARGO_SLOT_PREFIX REMOTE_CARGO_QUIET_LOCK REMOTE_CARGO_ADMIT_LOCK REMOTE_CARGO_DEVICE_LOCK REMOTE_CARGO_MIN_MEM_KIB

# Selection preflight: a count is taken from the listing command, and zero, a failure or a mismatch refuse.
check "select counts the listed tests" 0 "selected 3" -- rc select h "$tmp/wt" $tag - -- cargo list
check "select accepts the declared count" 0 "selected 3" -- rc select h "$tmp/wt" $tag 3 -- cargo list
check "select refuses a different count" 1 "lists 3 tests, expected 5" -- rc select h "$tmp/wt" $tag 5 -- cargo list
check "select refuses zero tests" 1 "zero tests" -- rc select h "$tmp/wt" $tag - -- cargo list0
check "select refuses a failing listing" 1 "selection command failed" -- rc select h "$tmp/wt" $tag - -- cargo listfail
check "select refuses a missing directory" 1 "no such directory" -- rc select h "$tmp/none" $tag - -- cargo list
check "select refuses a command that is not cargo" 2 "only a cargo command" -- rc select h "$tmp/wt" $tag - -- sh -c true

# Receipts: written for every start and every exit, once per job, with the counts the job logged.
check "start records the selected count" 0 "started" -- rc start --selected 7 h "$tmp/wt" $tag $tag-rc1 -- cargo mixed
check "wait on the receipt job" 0 "exit 0" -- rc wait h $tag-rc1 20s
check "the completion receipt counts pass, fail and skip" 0 "done.passed=4" -- rc receipt h $tag-rc1
check "the receipt has the failed count" 0 "done.failed=2" -- rc receipt h $tag-rc1
check "the receipt has the skipped count" 0 "done.skipped=1" -- rc receipt h $tag-rc1
check "the receipt has the exit" 0 "done.exit=0" -- rc receipt h $tag-rc1
check "the start receipt records the selected count" 0 "start.selected=7" -- rc receipt h $tag-rc1
check "the start receipt records the slot" 0 "start.slot=$tag" -- rc receipt h $tag-rc1
check "the start receipt records the command" 0 "start.command=cargo mixed" -- rc receipt h $tag-rc1
check "a start without --selected records none" 0 "start.selected=-" -- rc receipt h $tag-ok
check "start a nextest-style job" 0 "started" -- rc start h "$tmp/wt" $tag $tag-nx -- cargo nextest
rc wait h $tag-nx 20s > /dev/null 2>&1
check "a nextest receipt counts only the final summary: passed" 0 "done.passed=3" -- rc receipt h $tag-nx
check "a nextest receipt counts only the final summary: failed" 0 "done.failed=2" -- rc receipt h $tag-nx
check "a nextest receipt counts only the final summary: skipped" 0 "done.skipped=4" -- rc receipt h $tag-nx
check "a nextest receipt counts timed-out tests apart" 0 "done.timed_out=1" -- rc receipt h $tag-nx
# Each job's TMPDIR is the slot's <target>/rc-tmp, kept between jobs (an sccache server started by a
# job keeps it); entries older than a day go at the next start; a missing target is never created.
check "start a job in a slot with no target" 0 "started" -- rc start h "$tmp/wt" $tag $tag-tmp0 -- cargo tmpdir
rc wait h $tag-tmp0 20s > /dev/null 2>&1
[ ! -e "$W/mast-target-$tag" ] && pass "a missing slot target is not created for a TMPDIR" || fail "the job created $W/mast-target-$tag"
grep -q "/rc-tmp" "/tmp/$tag-tmp0.log" && fail "a job with no target got a TMPDIR under it" || pass "a job with no target keeps its TMPDIR"
mkdir -p "$W/mast-target-$tag/rc-tmp/old-fixture" "$W/mast-target-$tag/rc-tmp/new-fixture"
touch -d "3 days ago" "$W/mast-target-$tag/rc-tmp/old-fixture"
check "start a job that writes a fixture" 0 "started" -- rc start h "$tmp/wt" $tag $tag-tmp -- cargo tmpdir
check "the job's TMPDIR is the slot's rc-tmp" 0 "TMP=$W/mast-target-$tag/rc-tmp" -- rc wait h $tag-tmp 20s
[ -d "$W/mast-target-$tag/rc-tmp" ] && pass "the slot's TMPDIR outlives the job (a running sccache server keeps it)" || fail "the slot's TMPDIR was removed"
[ ! -e "$W/mast-target-$tag/rc-tmp/old-fixture" ] && [ -d "$W/mast-target-$tag/rc-tmp/new-fixture" ] && pass "only leftovers older than a day are cleared" || fail "the age cleanup removed the wrong entries: $(ls -A "$W/mast-target-$tag/rc-tmp")"
# With sccache as the wrapper, the job starts the server with a fixed TMPDIR first: a server
# outlives its job and serves other slots, so it must never keep a job's TMPDIR.
printf 'CARGO_TARGET_DIR=$HOME/Work/mast-target-%s; RUSTC_WRAPPER=sccache; export CARGO_TARGET_DIR RUSTC_WRAPPER\n' "$tag" > "$W/mast-slot-$tag.env"
rm -f "$tmp/home/sccache-start.log"
check "start an sccache job" 0 "started" -- rc start h "$tmp/wt" $tag $tag-tmp2 -- cargo tmpdir
check "the sccache job's own TMPDIR is still the slot's rc-tmp" 0 "TMP=$W/mast-target-$tag/rc-tmp" -- rc wait h $tag-tmp2 20s
grep -qx "SERVER_TMPDIR=$tmp/home/.cache/sccache-tmp" "$tmp/home/sccache-start.log" 2>/dev/null && pass "the sccache server is started with the fixed TMPDIR" || fail "the sccache server start saw: $(cat "$tmp/home/sccache-start.log" 2>&1)"
[ -d "$tmp/home/.cache/sccache-tmp" ] && pass "the fixed sccache TMPDIR exists" || fail "no fixed sccache TMPDIR"
rm -f "$W/mast-slot-$tag.env"
rm -rf "$W/mast-target-$tag"
rm -f /tmp/$tag-w.done.tmp
printf 'name=x\n' > /tmp/$tag-w.done.tmp
check "a half-written receipt is not a receipt" 2 "unknown job" -- rc receipt h $tag-w
rm -f /tmp/$tag-w.done.tmp
check "receipt of an unknown job" 2 "unknown job" -- rc receipt h $tag-nope

# Exactly-once consumption across a hand-off: two jobs, two consumers, each completion delivered once.
check "start the first parallel job" 0 "started" -- rc start h "$tmp/wt" $tag $tag-par1 -- cargo ok
check "start the second parallel job" 0 "started" -- rc start h "$tmp/wt" ${tag}x $tag-par2 -- cargo mixed
rc wait h $tag-par1 20s > /dev/null 2>&1
rc wait h $tag-par2 20s > /dev/null 2>&1
check "the first consumer takes the first completion" 0 "done.passed=1" -- rc consume h $tag-par1 owner-a
check "the first consumer takes the second completion" 0 "done.passed=4" -- rc consume h $tag-par2 owner-a
check "a successor sees the first as consumed" 3 "already consumed: owner-a" -- rc consume h $tag-par1 owner-b
check "a replayed wake sees the second as consumed" 3 "already consumed: owner-a" -- rc consume h $tag-par2 owner-a
p1=$(rc receipt h $tag-par1 | grep '^start.pid='); p2=$(rc receipt h $tag-par2 | grep '^start.pid=')
[ -n "$p1" ] && [ "$p1" != "$p2" ] && pass "parallel jobs keep distinct pids in their receipts" || fail "parallel receipts share a pid: $p1 / $p2"
check "a job with no receipt cannot be consumed" 2 "no completion receipt" -- rc consume h $tag-nope owner-a

# A runner killed without leaving an exit marker is reaped as lost, never invented.
check "start a job to lose" 0 "started" -- rc start h "$tmp/wt" $tag $tag-lost -- cargo sleep
sleep 1
kill -KILL "$(cat "/tmp/$tag-lost.pid")"
kill -KILL "$(cat "$tmp/sleep.pid")" 2>/dev/null
sleep 1
check "status reports the dead job" 1 "died" -- rc status h $tag-lost
check "the lost job gets a lost receipt" 0 "done.exit=lost" -- rc receipt h $tag-lost
check "a replayed status keeps the one receipt" 1 "died" -- rc status h $tag-lost
check "the lost receipt is consumed once" 0 "done.exit=lost" -- rc consume h $tag-lost owner-a
check "and not again" 3 "already consumed" -- rc consume h $tag-lost owner-b

# A job that ignores TERM is killed: its receipt says 137, and two stops racing to kill it leave one.
check "start a job that ignores TERM" 0 "started" -- rc start h "$tmp/wt" ${tag}k $tag-kill -- cargo stubborn
sleep 1
rc stop h $tag-kill > "$tmp/kill1.out" 2>&1 &
k1=$!
rc stop h $tag-kill > "$tmp/kill2.out" 2>&1 &
k2=$!
wait $k1 $k2
kill -KILL "$(cat "$tmp/sleep.pid")" 2>/dev/null
grep -q "killed: exit 137" "$tmp/kill1.out" "$tmp/kill2.out" && pass "a stop killed the stubborn job" || fail "no stop reported the kill"
check "the killed job has a 137 receipt" 0 "done.exit=137" -- rc receipt h $tag-kill
[ "$(ls /tmp/$tag-kill.done* | wc -l | tr -d ' ')" = 1 ] && pass "a racing kill left exactly one receipt" || fail "a racing kill left $(ls /tmp/$tag-kill.done*)"
check "wait reports the killed exit" 1 "exit 137" -- rc wait h $tag-kill 20s
check "the killed job is consumed once" 0 "done.exit=137" -- rc consume h $tag-kill owner-a
check "and not again after a kill" 3 "already consumed" -- rc consume h $tag-kill owner-b

[ "$failures" = 0 ] && echo "all passed" || echo "$failures failed"
