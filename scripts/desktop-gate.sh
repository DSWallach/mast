#!/bin/sh
# D-25 live gate for the desktop build host: is it free for another Cargo job?
#
# Usage: scripts/desktop-gate.sh <host> [seconds]   (runs itself on <host> over ssh -o BatchMode=yes)
#        scripts/desktop-gate.sh --local [seconds]  (measures this machine)
#
# Busy when memory use is above DESKTOP_GATE_MEM_PCT (85; was 75 until 2026-12-03, D-112) or CPU use
# is above DESKTOP_GATE_CPU_PCT (190),
# both averaged over [seconds] (a whole number, at least 1; default DESKTOP_GATE_SECS, else 5; was 30
# until 2026-12-03, D-110). CPU is the /proc/stat delta across the window; memory is the mean of
# /proc/meminfo read at its start and at its end. The [seconds] argument wins over DESKTOP_GATE_SECS.
# Exit 0 free, 1 busy, 2 error.
#
# CPU unit (David, 2026-12-03): percent of the physical cores, so an SMT host can reach
# 100% x threads per core (the 12-core / 24-thread desktop tops out at 200%). 190% there means
# 95% of all 24 hardware threads busy. CPU use is user+nice+system+irq+softirq+steal from
# /proc/stat; I/O wait counts as idle, because a thread waiting on the disk leaves its core free.
#
# The old manual check, `vmstat 30 2 | tail -1 | awk '{print 100-$15}'`, is the share of all
# logical CPUs (max 100%) and counts I/O wait as busy; the output shows it and its old 95% verdict
# for comparison.
#
# Test hooks: DESKTOP_GATE_STAT / DESKTOP_GATE_STAT2 (two /proc/stat samples; with STAT2 there is
# no sleep), DESKTOP_GATE_MEMINFO / DESKTOP_GATE_MEMINFO2 (start and end memory samples; without
# MEMINFO2 the end sample reads MEMINFO again), DESKTOP_GATE_CPUINFO.
set -eu

# The averaging window in seconds (D-110: 5 s). The only place the default is set.
WINDOW=${DESKTOP_GATE_SECS:-5}
# Memory admission threshold, percent used (D-112: 85, was 75; the desktop's fast swap absorbs
# overshoot). The only place the default is set.
MEM_PCT=${DESKTOP_GATE_MEM_PCT:-85}
# CPU admission threshold, percent of the physical cores (190 = 95% of 24 threads on the desktop).
# The only place the default is set.
CPU_PCT=${DESKTOP_GATE_CPU_PCT:-190}

GATE=$(cat <<'EOF'
secs=$1
stat=${DESKTOP_GATE_STAT:-/proc/stat}
meminfo=${DESKTOP_GATE_MEMINFO:-/proc/meminfo}
cpuinfo=${DESKTOP_GATE_CPUINFO:-/proc/cpuinfo}
# Set by the caller below from CPU_PCT and MEM_PCT.
cpu_max=${DESKTOP_GATE_CPU_PCT:-}
mem_max=${DESKTOP_GATE_MEM_PCT:-}
for v in "$secs" "$cpu_max" "$mem_max"; do
    case $v in ('' | *[!0-9]*) echo "error: not a whole number: '$v'"; exit 2 ;; esac
done
[ "$secs" -ge 1 ] || { echo "error: the window must be at least 1 second, got '$secs'"; exit 2; }
# MemTotal and MemAvailable, read at the start and the end of the window.
memsample() { awk '/^(MemTotal|MemAvailable):/ {printf "%s %s ", $1, $2}' "$1"; }
a=$(head -1 "$stat") || { echo "error: cannot read $stat"; exit 2; }
m1=$(memsample "$meminfo") || { echo "error: cannot read $meminfo"; exit 2; }
if [ -n "${DESKTOP_GATE_STAT2:-}" ]; then b=$(head -1 "$DESKTOP_GATE_STAT2"); else sleep "$secs"; b=$(head -1 "$stat"); fi
m2=$(memsample "${DESKTOP_GATE_MEMINFO2:-$meminfo}") || { echo "error: cannot read ${DESKTOP_GATE_MEMINFO2:-$meminfo}"; exit 2; }
# Logical CPUs and physical cores (distinct physical id + core id pairs).
threads=$(grep -c '^processor' "$cpuinfo")
cores=$(awk -F': *' '/^physical id/ {p = $2} /^core id/ {seen[p "-" $2] = 1} END {n = 0; for (k in seen) n++; print n}' "$cpuinfo")
[ "${cores:-0}" -gt 0 ] || cores=$threads
printf '%s\n%s\n' "$a" "$b" | awk -v threads="$threads" -v cores="$cores" -v cpu_max="$cpu_max" \
    -v mem_max="$mem_max" -v secs="$secs" -v meminfo="$meminfo" -v m1="$m1" -v m2="$m2" '
    NR == 1 { for (i = 2; i <= NF; i++) a[i] = $i; next }
    NR == 2 { for (i = 2; i <= NF; i++) d[i] = $i - a[i] }
    END {
        # user nice system idle iowait irq softirq steal (guest time is already inside user/nice).
        total = 0; for (i = 2; i <= 9; i++) total += d[i]
        if (total <= 0) { print "error: no CPU time elapsed between samples"; exit 2 }
        idle = d[5]; iowait = d[6]; busy = total - idle - iowait
        share = busy / total                        # of all logical CPUs
        cpu = 100 * share * threads / cores         # percent of the physical cores
        legacy = 100 * (total - idle) / total       # vmstat 100-id: logical CPUs, I/O wait as busy
        # Memory: mean of the used share at the start (m1) and the end (m2) of the window.
        n1 = split(m1, f1, " "); n2 = split(m2, f2, " ")
        for (i = 1; i < n1; i += 2) { if (f1[i] == "MemTotal:") mt1 = f1[i + 1]; if (f1[i] == "MemAvailable:") ma1 = f1[i + 1] }
        for (i = 1; i < n2; i += 2) { if (f2[i] == "MemTotal:") mt2 = f2[i + 1]; if (f2[i] == "MemAvailable:") ma2 = f2[i + 1] }
        if (mt1 <= 0 || mt2 <= 0) { print "error: no MemTotal in " meminfo; exit 2 }
        mem1 = 100 * (mt1 - ma1) / mt1; mem2 = 100 * (mt2 - ma2) / mt2
        mem = (mem1 + mem2) / 2
        mt = (mt1 + mt2) / 2; ma = (ma1 + ma2) / 2
        printf "raw: %ds of /proc/stat jiffies: total %d, idle %d, iowait %d, busy %d; %d logical CPUs on %d physical cores; mean MemTotal %d KiB, mean MemAvailable %d KiB\n", secs, total, idle, iowait, busy, threads, cores, mt, ma
        printf "cpu: %.1f%% of %d cores (max %d%%) = %.1f%% of %d threads; legacy vmstat 100-id: %.1f%%\n", cpu, cores, 100 * threads / cores, 100 * share, threads, legacy
        printf "mem: %.1f%% used, averaged over %ds (start %.1f%%, end %.1f%%)\n", mem, secs, mem1, mem2
        old = (legacy > 95 || mem > mem_max) ? "busy" : "free"
        new = (cpu > cpu_max || mem > mem_max) ? "busy" : "free"
        printf "old gate (vmstat 100-id <= 95%%, mem <= %d%%): %s\n", mem_max, old
        printf "gate (cpu <= %d%% of cores, mem <= %d%%): %s\n", cpu_max, mem_max, new
        exit new == "busy" ? 1 : 0
    }'
EOF
)

if [ "${1:-}" = --local ]; then
    shift
    DESKTOP_GATE_CPU_PCT=$CPU_PCT DESKTOP_GATE_MEM_PCT=$MEM_PCT exec sh -c "$GATE" sh "${1:-$WINDOW}"
fi
[ $# -ge 1 ] || { sed -n '4,5p' "$0" >&2; exit 2; }
host=$1 secs=${2:-$WINDOW}
case $secs in ('' | *[!0-9]*) echo "error: not a whole number: '$secs'" >&2; exit 2 ;; esac
[ "$secs" -ge 1 ] || { echo "error: the window must be at least 1 second, got '$secs'" >&2; exit 2; }
printf '%s\n' "$GATE" | ssh -o BatchMode=yes -o ConnectTimeout=10 "$host" \
    "DESKTOP_GATE_CPU_PCT=$CPU_PCT DESKTOP_GATE_MEM_PCT=$MEM_PCT sh -s $secs"
