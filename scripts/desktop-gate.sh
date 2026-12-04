#!/bin/sh
# D-25 live gate for the desktop build host: is it free for another Cargo job?
#
# Usage: scripts/desktop-gate.sh <host> [seconds]   (runs itself on <host> over ssh -o BatchMode=yes)
#        scripts/desktop-gate.sh --local [seconds]  (measures this machine)
#
# Busy when memory use is above DESKTOP_GATE_MEM_PCT (75) or CPU use, averaged over [seconds]
# (DESKTOP_GATE_SECS, default 5; was 30 until 2026-12-03, D-110), is above DESKTOP_GATE_CPU_PCT (190).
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
# no sleep), DESKTOP_GATE_MEMINFO, DESKTOP_GATE_CPUINFO.
set -eu

# The averaging window in seconds (D-110: 5 s). The only place the default is set.
WINDOW=${DESKTOP_GATE_SECS:-5}

GATE=$(cat <<'EOF'
secs=$1
stat=${DESKTOP_GATE_STAT:-/proc/stat}
meminfo=${DESKTOP_GATE_MEMINFO:-/proc/meminfo}
cpuinfo=${DESKTOP_GATE_CPUINFO:-/proc/cpuinfo}
cpu_max=${DESKTOP_GATE_CPU_PCT:-190}
mem_max=${DESKTOP_GATE_MEM_PCT:-75}
for v in "$secs" "$cpu_max" "$mem_max"; do
    case $v in ('' | *[!0-9]*) echo "error: not a whole number: '$v'"; exit 2 ;; esac
done
a=$(head -1 "$stat") || { echo "error: cannot read $stat"; exit 2; }
if [ -n "${DESKTOP_GATE_STAT2:-}" ]; then b=$(head -1 "$DESKTOP_GATE_STAT2"); else sleep "$secs"; b=$(head -1 "$stat"); fi
# Logical CPUs and physical cores (distinct physical id + core id pairs).
threads=$(grep -c '^processor' "$cpuinfo")
cores=$(awk -F': *' '/^physical id/ {p = $2} /^core id/ {seen[p "-" $2] = 1} END {n = 0; for (k in seen) n++; print n}' "$cpuinfo")
[ "${cores:-0}" -gt 0 ] || cores=$threads
printf '%s\n%s\n' "$a" "$b" | awk -v threads="$threads" -v cores="$cores" -v cpu_max="$cpu_max" \
    -v mem_max="$mem_max" -v secs="$secs" -v meminfo="$meminfo" '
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
        while ((getline line < meminfo) > 0) {
            split(line, f, /[: ]+/)
            if (f[1] == "MemTotal") mt = f[2]; if (f[1] == "MemAvailable") ma = f[2]
        }
        if (mt <= 0) { print "error: no MemTotal in " meminfo; exit 2 }
        mem = 100 * (mt - ma) / mt
        printf "raw: %ds of /proc/stat jiffies: total %d, idle %d, iowait %d, busy %d; %d logical CPUs on %d physical cores; MemTotal %d KiB, MemAvailable %d KiB\n", secs, total, idle, iowait, busy, threads, cores, mt, ma
        printf "cpu: %.1f%% of %d cores (max %d%%) = %.1f%% of %d threads; legacy vmstat 100-id: %.1f%%\n", cpu, cores, 100 * threads / cores, 100 * share, threads, legacy
        printf "mem: %.1f%% used\n", mem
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
    exec sh -c "$GATE" sh "${1:-$WINDOW}"
fi
[ $# -ge 1 ] || { sed -n '4,5p' "$0" >&2; exit 2; }
host=$1 secs=${2:-$WINDOW}
case $secs in ('' | *[!0-9]*) echo "error: not a whole number: '$secs'" >&2; exit 2 ;; esac
printf '%s\n' "$GATE" | ssh -o BatchMode=yes -o ConnectTimeout=10 "$host" \
    "DESKTOP_GATE_CPU_PCT=${DESKTOP_GATE_CPU_PCT:-190} DESKTOP_GATE_MEM_PCT=${DESKTOP_GATE_MEM_PCT:-75} sh -s $secs"
