#!/bin/sh
# Tests scripts/desktop-gate.sh with fixed /proc samples: the CPU unit (percent of physical cores,
# up to 200% on SMT), I/O wait counted as idle, the 190% and 75% thresholds, and the old verdict.
# Run: sh scripts/tests/test-desktop-gate.sh
set -u
here=$(cd "$(dirname "$0")" && pwd)
gate=$here/../desktop-gate.sh
tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
failures=0
# 24 threads on 12 cores, one socket.
: > $tmp/cpuinfo
i=0; while [ $i -lt 24 ]; do printf 'processor\t: %d\nphysical id\t: 0\ncore id\t\t: %d\n\n' $i $((i % 12)) >> $tmp/cpuinfo; i=$((i + 1)); done
printf 'MemTotal:       1000000 kB\nMemFree: 1 kB\nMemAvailable:    500000 kB\n' > $tmp/mem50
printf 'MemTotal:       1000000 kB\nMemAvailable:    200000 kB\n' > $tmp/mem80
printf 'MemTotal:       1000000 kB\nMemAvailable:     0 kB\n' > $tmp/mem100
echo 'cpu  0 0 0 0 0 0 0 0 0 0' > $tmp/s1
# sample <user> <idle> <iowait>: second /proc/stat line, out of 1000 jiffies with system 0.
sample() { echo "cpu  $1 0 0 $2 $3 0 0 0 0 0" > $tmp/s2; }
run() {
    want_rc=$1 want=$2 mem=$3; shift 3
    out=$(DESKTOP_GATE_STAT=$tmp/s1 DESKTOP_GATE_STAT2=$tmp/s2 DESKTOP_GATE_MEMINFO=$tmp/$mem \
        DESKTOP_GATE_CPUINFO=$tmp/cpuinfo "$@" sh "$gate" --local ${secs_arg:-} 2>&1); rc=$?
    if [ "$rc" = "$want_rc" ] && printf '%s\n' "$out" | grep -qF -- "$want"; then echo "ok   - $want"
    else echo "FAIL - want rc $want_rc and '$want', got rc $rc: $out"; failures=$((failures + 1)); fi
}
sample 900 100 0
run 0 "cpu: 180.0% of 12 cores (max 200%) = 90.0% of 24 threads" mem50
run 0 "gate (cpu <= 190% of cores, mem <= 75%): free" mem50
sample 960 40 0
run 1 "cpu: 192.0% of 12 cores" mem50
run 1 "old gate (vmstat 100-id <= 95%, mem <= 75%): busy" mem50
sample 500 300 200
run 0 "legacy vmstat 100-id: 70.0%" mem50
run 0 "cpu: 100.0% of 12 cores" mem50
sample 900 0 100
# I/O wait: busy under the old check, free under the new one (exit code follows the new gate).
run 0 "old gate (vmstat 100-id <= 95%, mem <= 75%): busy" mem50
run 0 "gate (cpu <= 190% of cores, mem <= 75%): free" mem50
sample 100 900 0
run 1 "mem: 80.0% used" mem80
run 1 "gate (cpu <= 190% of cores, mem <= 75%): busy" mem80
run 1 "gate (cpu <= 5% of cores" mem50 env DESKTOP_GATE_CPU_PCT=5
sample 0 0 0
run 2 "error: no CPU time elapsed" mem50
run 2 "error: not a whole number" mem50 env DESKTOP_GATE_MEM_PCT=x
sample 900 100 0
run 0 "raw: 5s of /proc/stat" mem50
run 2 "error: not a whole number" mem50 env DESKTOP_GATE_SECS=x
sample 900 100 0
# Memory is the mean of the start and end samples: 50% and 100% average to 75% (free at <= 75%),
# 80% and 100% to 90% (busy).
run 0 "mem: 75.0% used, averaged over 5s (start 50.0%, end 100.0%)" mem50 env DESKTOP_GATE_MEMINFO2=$tmp/mem100
run 1 "mem: 90.0% used" mem80 env DESKTOP_GATE_MEMINFO2=$tmp/mem100
run 1 "gate (cpu <= 190% of cores, mem <= 75%): busy" mem80 env DESKTOP_GATE_MEMINFO2=$tmp/mem100
# Without MEMINFO2 both samples read MEMINFO.
run 0 "mem: 50.0% used, averaged over 5s (start 50.0%, end 50.0%)" mem50
# The window: DESKTOP_GATE_SECS reaches the output, the [seconds] argument wins over it, 0 is refused.
run 0 "raw: 7s of /proc/stat" mem50 env DESKTOP_GATE_SECS=7
secs_arg=3; run 0 "raw: 3s of /proc/stat" mem50 env DESKTOP_GATE_SECS=7
secs_arg=0; run 2 "error: the window must be at least 1 second" mem50
unset secs_arg
run 2 "error: the window must be at least 1 second" mem50 env DESKTOP_GATE_SECS=0
[ $failures = 0 ] && echo "all passed" || echo "$failures failed"
exit $failures
