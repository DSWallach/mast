#!/bin/sh
# Start a detached command on a remote build host and wait for it through an exit marker.
# Never matches processes by command line; liveness is the job's own pid file, checked against the
# process start time recorded with it so a reused pid is not mistaken for the job.
#
# POSIX sh (dash, or bash 4+ as sh). macOS /bin/sh and /bin/bash are bash 3.2, which cannot parse the
# here-documents inside $(...) below ("syntax error near unexpected token ;;"), so under bash < 4 this
# runs itself again with a newer bash (Homebrew's) or stops with a clear message. The build queue runs
# it as `sh remote-cargo.sh`, so the shebang alone would not help.
if [ -n "${BASH_VERSION:-}" ] && [ "${BASH_VERSINFO:-0}" -lt 4 ]; then
    for rc_bash in ${REMOTE_CARGO_BASH:-} /opt/homebrew/bin/bash /usr/local/bin/bash; do
        if [ -x "$rc_bash" ] && "$rc_bash" -c '[ "${BASH_VERSINFO:-0}" -ge 4 ]' 2>/dev/null; then
            exec "$rc_bash" --posix "$0" "$@"
        fi
    done
    echo "remote-cargo.sh: needs a POSIX sh or bash 4+; this is bash $BASH_VERSION (macOS /bin/sh). Install a newer bash (brew install bash) or set REMOTE_CARGO_BASH." >&2
    exit 2
fi
set -eu

usage() {
    cat >&2 <<'EOF'
Usage:
  scripts/remote-cargo.sh start [--device-serial <serial> | --admit | --quiet-window] [--owner <name>]
                                [--checkout <repo> <sha> <target dir> <0|1>]
                                <host> <remote worktree> <slot> <name> -- cargo <args...>
  scripts/remote-cargo.sh select [--checkout <repo> <sha> <target dir> <0|1>]
                                 <host> <remote worktree> <slot> <expected|-> -- cargo <list command...>
  scripts/remote-cargo.sh receipt <host> <name>
  scripts/remote-cargo.sh consume <host> <name> <who>
  scripts/remote-cargo.sh wait <host> <name> <minutes|Ns>
  scripts/remote-cargo.sh status <host> <name>
  scripts/remote-cargo.sh stop <host> <name>
  scripts/remote-cargo.sh fence <host> <name>
  scripts/remote-cargo.sh audit <host> <remote worktree> <slot> [entries]
--checkout: create or move <remote worktree> to commit <sha> of <repo> as part of the start, under the slot
lock and only once the slot is idle, so no other start (from any machine) can move it between the checkout
and the job. It writes ~/Work/mast-slot-<slot>.env (CARGO_TARGET_DIR ~/<target dir>, CARGO_INCREMENTAL
<0|1>) unless an unmanaged file is there. <repo> and <target dir> are relative to $HOME.
fence: settle a start whose answer was lost. Prints "fenced" when the job has not started and now never
will, "started" when its runner claimed it, "exit <code>" for a process result, or "infrastructure <reason>"
for a wrapper failure or ambiguous shell exit. The name stays used either way.
Checkout guard: --checkout (start and select) is the only way a slot checkout moves; every move is
named in the checkout's HEAD reflog ("remote-cargo start <name> slot=<slot>: moving from X to Y") and
appended to ~/Work/mast-slot-checkouts.log. While a job runs in a linked git worktree its runner holds
that worktree's index.lock ("remote-cargo <name> ..."), so a raw git checkout, switch or reset --hard
there fails. The runner records HEAD and the newest reflog entry at the start, looks again every
REMOTE_CARGO_WATCH_SECS (15) and at the end, and a change stops the job and makes its result
"infrastructure slot-moved" ("slot checkout changed mid-job (was X, now Y)" in the log and the
completion receipt, which records checkout=unchanged|moved|unwatched). audit prints a slot's guard, job
file and recent HEAD moves, marking the ones remote-cargo did not make.
select: runs the listing command in the slot checkout and counts its non-blank stdout lines, under the slot
lock and after --checkout; refuses a failing command, zero tests, a count other than <expected>, or a busy
slot when it has to check out. start --selected <n> records that count.
Receipts: /tmp/<name>.receipt (start: slot, target, SHA, pid, command, selected) and /tmp/<name>.done
(exit, passed, failed, skipped; exit=lost when the job died unseen), both written by temp file and rename
and the completion receipt before the exit marker. consume prints the completion receipt once and marks
/tmp/<name>.consumed; later calls exit 3, so a hand-off successor handles each completion exactly once.
--owner <name> (default macbook): who the job is for, recorded in /tmp/<name>.owner. The MacBook manages every
desktop slot (a-e), so only --owner macbook is accepted; any other owner, including the retired laptop, is
refused. Slot policy (D-73 as amended by D-75; the caller picks the slot, the script only checks the
slot list): a b c by default, targets on /mnt/rust-builds; d and e are overflow slots, targets on
/home, used when CPU and RAM pass the D-25 gate and either a b c are all busy or /mnt/rust-builds
lacks disk. f, g and h are retired. The script does not classify jobs.
--admit: concurrent slots. Only the slots in REMOTE_CARGO_SLOTS (default a b c d e; f, g, h are retired), each in ~/Work/mast-wt-build-<slot> with CARGO_TARGET_DIR
~/Work/mast-target-<slot>, and CARGO_INCREMENTAL from the slot env (--checkout <0|1>; 0 when the env is missing or leaves it unset, outside slot a), and CARGO_BUILD_JOBS, NEXTEST_TEST_THREADS and RUST_TEST_THREADS default to 6 (a-d: 4 slots x 6 = 24 cores) when the slot env sets none. Refuses when REMOTE_CARGO_MAX_JOBS (6)
jobs already run, when free disk on the filesystem of the slot's CARGO_TARGET_DIR (symlinks followed, not $HOME) after reserving 10 GiB per running job whose target is on that same filesystem is under 15 GiB, or when
MemAvailable less 1 GiB per running job (D-112; was 2 GiB) is under 4 GiB. Below the 50 GiB planning target an
--admit start first prunes its own idle slot under the slot and dir locks (desktop-auto-prune.py --slot --admit:
incremental caches, stale profiles and surplus build units, debug/ only below the floor; REMOTE_CARGO_PRUNE, default
~/.local/libexec/mast/desktop-auto-prune.py), then measures again; it refuses only below the floor and warns below
the target. Another admitted start for a slot that is being pruned fails at once (slot <s> busy: ... is pruning). When an --admit or --quiet-window job ends, after its exit marker, the runner runs the same script
with --slot --job-end, which trims the shared sccache dir to its cap and, when the volume is under the prune
trigger, prunes the slot's incremental caches, stale profiles and build units the job did not use (debug/ only below
the critical level), under the slot and checkout dir locks. Every job gets SCCACHE_CACHE_SIZE=20G unless its slot
env sets one. A cargo clean in a slot whose
target is a symlink runs against the resolved directory, and the runner restores the link (and the emptied
directory) if the job removed it. It shares the device lock, so it excludes
--device-serial jobs, and it holds the quiet-window lock shared. --quiet-window: same slot policy; needs an
idle host and takes both locks exclusively. Every start, with or without an option, holds the quiet-window
lock shared, so no start runs during a window. The options cannot be combined.
<name> is [A-Za-z0-9._-]+ and is single-use; <slot> is [A-Za-z0-9_-]+ (a-e). The command after
`--` must be a `cargo` command, or scripts/run_release_tests.sh (the release gate run, from the
worktree), and runs verbatim. Files on the host:
/tmp/<name>.log|.pid|.start|.claim|.exit.
Exit codes (wait): 0 job ok, 1 job failed, 2 unknown job/usage, 124 timeout, 125 job died
without an exit marker, 255 ssh failure. start/status: 0 ok, 1 refused/not running.
stop: 0 stopped or already finished, 1 not running or not the job's own process, 2 unknown job.
EOF
    exit 2
}

# Single-quote every argument so the remote login shell passes them through untouched.
quote() {
    for arg in "$@"; do
        printf "'%s' " "$(printf %s "$arg" | sed "s/'/'\\\\''/g")"
    done
}

# starttime <pid> and alive <name>, defined in every remote script. alive is true when the job's
# runner is still the process that wrote its pid file: the launcher records the runner's start time
# in <name>.start once the runner has published its pid, so a pid the host has since reused for an
# unrelated process (the runner was killed without leaving an exit marker) does not count.
# starttime prefers field 22 of /proc/<pid>/stat (ticks since boot, which cannot drift between two
# reads) and falls back to the `ps` start time where there is no /proc.
ALIVE=$(cat <<'EOF'
starttime() {
    if [ -r "/proc/$1/stat" ]; then
        s=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
        # Drop "pid (comm" up to its last close paren; the comm may hold spaces. Field 22 is then 20th.
        rp=")"
        ( set -- ${s##*"$rp" }; eval "echo \${20}" )
    else
        ps -o lstart= -p "$1" 2>/dev/null | tr -s ' '
    fi
}
job_result() {
    marker=$(cat "$1.exit") || return 1
    if [ "$marker" != "${marker#infrastructure }" ]; then
        printf '%s\n' "$marker"
        return
    fi
    marker=${marker#exit }
    if [ "$marker" = 126 ] || [ "$marker" = 127 ]; then
        printf 'infrastructure ambiguous-exit-%s\n' "$marker"
    else
        printf 'exit %s\n' "$marker"
    fi
}
# exit_receipt <name> <exit>: the completion receipt for a job whose runner cannot write it. Create-once
# via ln, so it never replaces a receipt the runner (or another caller) already wrote.
exit_receipt() {
    lf=/tmp/$1
    [ ! -e "$lf.done" ] || return 0
    { echo "name=$1"; echo "exit=$2"; echo "finished_epoch=$(date +%s)"; } > "$lf.done.x.$$" &&
        { ln "$lf.done.x.$$" "$lf.done" 2>/dev/null || true; }
    rm -f "$lf.done.x.$$"
}
lost_receipt() { exit_receipt "$1" lost; }
alive() {
    [ -n "$1" ] || return 1
    p=$(cat "/tmp/$1.pid" 2>/dev/null) || return 1
    { [ -n "$p" ] && kill -0 "$p" 2>/dev/null; } || return 1
    [ -s "/tmp/$1.start" ] || return 0
    [ "$(starttime "$p")" = "$(cat "/tmp/$1.start")" ]
}
# Slot checkout guard. While a job runs in a linked git worktree (every slot checkout is one), its
# runner holds that worktree's index.lock with "remote-cargo <name> ..." in it, so a raw git checkout,
# switch, reset --hard/--mixed, merge, stash or commit there fails ("Unable to create .../index.lock:
# File exists"); git status, rev-parse and build-revision.sh still work. Only remote-cargo writes or
# removes a guard, and only under the slot lock or as the job's own runner.
# guard_file <dir>: the index.lock path of a linked worktree; fails for a main checkout or a non-repo.
guard_file() {
    gd=$(git -C "$1" rev-parse --absolute-git-dir 2>/dev/null) || return 1
    gc=$(git -C "$1" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || return 1
    [ "$gd" != "$gc" ] || return 1
    printf '%s/index.lock\n' "$gd"
}
# guard_clear <dir>: succeed when the checkout has no guard, or only one whose job is over (removed
# here, and logged). Otherwise print why and fail: a running job's guard (another slot name aliasing
# this checkout) or a lock git itself holds.
guard_clear() {
    gf=$(guard_file "$1") || return 0
    [ -e "$gf" ] || return 0
    gl=$(cat "$gf" 2>/dev/null || true)
    case $gl in
    "remote-cargo "*)
        gj=${gl#remote-cargo }; gj=${gj%% *}
        if [ -n "$gj" ] && [ ! -e "/tmp/$gj.exit" ] && alive "$gj"; then
            echo "refused: slot checkout $1 is held by running job $gj"; return 1
        fi
        rm -f "$gf"
        checkout_log "stale-guard-cleared dir=$1 job=$gj" ;;
    *)
        echo "refused: a git operation holds $gf (not a remote-cargo guard); if no git process runs in $1, remove the file"
        return 1 ;;
    esac
}
# guard_release <file> <name>: remove a guard only while it is still this job's.
guard_release() {
    [ -n "$1" ] && [ -e "$1" ] || return 0
    gl=$(cat "$1" 2>/dev/null || true)
    case $gl in ("remote-cargo $2 "*) rm -f "$1" ;; esac
}
physical() {
    if [ -d "$1" ]; then (cd "$1" && pwd -P); else
        up=$(cd "$(dirname "$1")" 2>/dev/null && pwd -P) || return 0
        printf '%s/%s\n' "$up" "$(basename "$1")"
    fi
}
# dir_lock <dir>: take the lock of one slot checkout directory on descriptor 4, keyed by its physical
# path, so two slot names (or two hosts' profiles) that point at the same directory cannot check it out
# or start in it at the same time. The slot lock is per slot NAME; this one is per directory. Take it
# after the slot lock (always in that order). Its git commands keep it, like the slot lock.
dir_lock() {
    dl=$(physical "$1"); [ -n "$dl" ] || dl=$1
    dlf=${REMOTE_CARGO_DIR_LOCK_PREFIX:-/tmp/remote-cargo-dir-}$(printf %s "$dl" | cksum | cut -d" " -f1).lock
    exec 4> "$dlf" && flock -w "${REMOTE_CARGO_DIR_LOCK_WAIT:-20}" 4
}
# head_check <repo> <dir> <sha>: succeed when the checkout's HEAD is the full commit <sha> names; else
# print "slot checkout not at requested sha (want X, have Y)" and fail.
head_check() {
    hw=$(git -C "$1" rev-parse --verify -q "$3^{commit}" 2>/dev/null) || hw=$3
    hh=$(git -C "$2" rev-parse HEAD 2>/dev/null) || hh=unknown
    [ "$hw" = "$hh" ] && return 0
    echo "slot checkout $2 not at requested sha (want $hw, have $hh)"; return 1
}
# checkout_log <fields>: one attribution line per slot checkout move, for tracing who moved what when.
checkout_log() {
    echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) $*" >> "${REMOTE_CARGO_CHECKOUT_LOG:-$HOME/Work/mast-slot-checkouts.log}" 2>/dev/null || true
}
# slot_checkout <repo> <dir> <sha> <slot> <name> <via>: the one place a slot checkout is created or
# moved. Callers hold the slot lock and have checked the slot idle. The reflog entry names the job
# ("remote-cargo <via> <name> slot=<slot>: moving from X to Y"), so an entry that starts with
# "checkout:" or "reset:" in a slot's reflog was made by hand. Prints why on failure.
slot_checkout() {
    srepo=$1 sdir=$2 ssha=$3 sslot=$4 sname=$5 svia=$6
    # Hooks, the fsmonitor daemon and background maintenance are off so nothing outlives git holding
    # the slot lock; the launcher's other lock descriptors are not passed on.
    slotgit() {
        git -c core.hooksPath=/dev/null -c core.fsmonitor=false -c gc.auto=0 -c maintenance.auto=false "$@" >/dev/null 2>&1 6>&- 7>&- 8>&-
    }
    [ -e "$srepo/.git" ] || { echo "no repository at $srepo on this host"; return 1; }
    git -C "$srepo" cat-file -e "$ssha^{commit}" 2>/dev/null || { echo "commit $ssha is not on this host; push the branch to it first"; return 1; }
    if [ ! -e "$sdir/.git" ]; then
        slotgit -C "$srepo" worktree add --detach "$sdir" "$ssha" || { echo "could not create the slot checkout $sdir"; return 1; }
    fi
    guard_clear "$sdir" || return 1
    sold=$(git -C "$sdir" rev-parse HEAD 2>/dev/null || echo none)
    # Always, even when HEAD already names the commit: an interrupted checkout can leave tracked
    # files that differ from it. Unchanged files are not rewritten.
    GIT_REFLOG_ACTION="remote-cargo $svia $sname slot=$sslot: moving from $sold to $ssha" \
        slotgit -C "$sdir" checkout --detach --force "$ssha" || { echo "could not check out $ssha in $sdir"; return 1; }
    checkout_log "slot=$sslot dir=$sdir from=$sold to=$(git -C "$sdir" rev-parse HEAD 2>/dev/null) job=$sname via=$svia"
}
EOF
)

# run_remote <host> <script> [args...]: feed <script> to `sh -s` on the host.
run_remote() {
    host=$1 script=$2
    shift 2
    printf '%s\n%s\n' "$ALIVE" "$script" | ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=30 \
        "$host" "sh -s -- $(quote "$@")"
}

START=$(cat <<'EOF'
dir=$1 slot=$2 name=$3 device=$4 mode=$5 repo=$6 sha=$7 target=$8 incr=$9
owner=${10} selected=${11}
shift 11
# --admit / --quiet-window limit defaults; ~/Work/mast-remote-cargo.conf or the environment overrides
# each. The only place each default is set.
MAX_JOBS_DEFAULT=6
JOB_RESERVE_KIB_DEFAULT=10485760  # 10 GiB of disk held back per running job on the same filesystem
MIN_MEM_KIB_DEFAULT=4194304       # 4 GiB MemAvailable floor
JOB_MEM_KIB_DEFAULT=1048576       # 1 GiB of memory held back per running job (D-112; was 2 GiB)
f=/tmp/$name
pfx=${REMOTE_CARGO_SLOT_PREFIX:-/tmp/remote-cargo-slot-}
slotf=$pfx$slot.job
quietlock=${REMOTE_CARGO_QUIET_LOCK:-/tmp/remote-cargo-quiet.lock}
admitlock=${REMOTE_CARGO_ADMIT_LOCK:-/tmp/remote-cargo-admit.lock}
devlock=${REMOTE_CARGO_DEVICE_LOCK:-/tmp/remote-cargo-device.lock}
busy() { [ -n "$1" ] && [ ! -e "/tmp/$1.exit" ] && alive "$1"; }
guardf=
fail() { echo "$1"; [ -z "$guardf" ] || guard_release "$guardf" "$name"; rm -f "$f.pid"; exit 1; }
# holder <file>: the first word of a holder file when that job is still running, else "unknown".
holder() { h=$(cut -d' ' -f1 "$1" 2>/dev/null || true); if busy "$h"; then echo "$h"; else echo unknown; fi; }
# conf <VAR> <default>: a limit from the environment or from ~/Work/mast-remote-cargo.conf (POSIX sh).
# The file is read in a subshell (its last command must succeed, or the start is
# refused), only for --admit and --quiet-window starts, so it cannot change this
# script's own variables.
conf() { ( if [ -f "$HOME/Work/mast-remote-cargo.conf" ]; then . "$HOME/Work/mast-remote-cargo.conf" || exit 1; fi; eval "printf %s \"\${$1:-$2}\"" ); }
confbad="refused: cannot read ~/Work/mast-remote-cargo.conf (a syntax error or a failing command)"
slotbad="infrastructure slot-env: cannot read the slot env ~/Work/mast-slot-<slot>.env (a syntax error or a failing command)"
num() { case $2 in ('' | *[!0-9]*) fail "refused: $1 is not a number: '$2'" ;; esac; }
# With --checkout the directory may not exist yet: it is created under the slot lock below.
[ "$sha" = - ] || case $dir in (/*) ;; (*) dir=$HOME/$dir ;; esac
if [ "$sha" = - ] && [ ! -d "$dir" ]; then echo "infrastructure cwd: no such directory on host: $dir"; exit 1; fi
# fsinfo <slot>: "<device id> <free KiB> <mount point>" for the filesystem that holds the slot's Cargo
# target (~/Work/mast-target-<slot>). A symlinked target is resolved and must resolve to an existing
# directory (a dangling link or an unmounted /mnt/... is not measured on some other filesystem); a plain
# absent target is measured at its nearest existing parent. The device id (stat %d) decides which
# filesystem a path is on; df only supplies the free space. Prints nothing on any failure.
fsinfo() {
    ft=$HOME/Work/mast-target-$1
    if [ -L "$ft" ]; then
        fp=$(readlink -f "$ft" 2>/dev/null) && [ -d "$fp" ] || return 0
    else
        fp=$ft
        while [ ! -e "$fp" ] && [ "$fp" != / ]; do fp=$(dirname "$fp"); done
    fi
    fdev=$(stat -c %d "$fp" 2>/dev/null) || return 0
    case $fdev in ('' | *[!0-9]*) return 0 ;; esac
    df -Pk "$fp" 2>/dev/null | awk -v d="$fdev" 'NR == 2 && $4 ~ /^[0-9]+$/ { print d, $4, $6 }'
}
# physical <path>: the physical path of a directory, or of its parent when it does not exist yet.
if [ -e "$f.log" ] || [ -e "$f.exit" ] || [ -e "$f.claim" ]; then echo "name in use: $name"; exit 1; fi
(set -C; echo $$ > "$f.pid") 2>/dev/null || { echo "name in use: $name"; exit 1; }
for helper in flock setsid nohup sh mv; do
    command -v "$helper" >/dev/null 2>&1 || fail "infrastructure missing launcher helper: $helper"
done
# The MacBook manages every desktop slot (a-e). The laptop is retired and no other owner is accepted.
[ "$owner" = macbook ] || fail "refused: only --owner macbook may start jobs on this host, the laptop is retired (got $owner)"
if [ "$mode" != - ]; then
    # Resource policy for the concurrent slots: a known slot, its own checkout, its own cache.
    max=$(conf REMOTE_CARGO_MAX_JOBS "$MAX_JOBS_DEFAULT") || fail "$confbad"; num REMOTE_CARGO_MAX_JOBS "$max"
    reserve=$(conf REMOTE_CARGO_JOB_RESERVE_KIB "$JOB_RESERVE_KIB_DEFAULT") || fail "$confbad"; num REMOTE_CARGO_JOB_RESERVE_KIB "$reserve"
    minmem=$(conf REMOTE_CARGO_MIN_MEM_KIB "$MIN_MEM_KIB_DEFAULT") || fail "$confbad"; num REMOTE_CARGO_MIN_MEM_KIB "$minmem"
    jobmem=$(conf REMOTE_CARGO_JOB_MEM_KIB "$JOB_MEM_KIB_DEFAULT") || fail "$confbad"; num REMOTE_CARGO_JOB_MEM_KIB "$jobmem"
    slots=$(conf REMOTE_CARGO_SLOTS "a b c d e") || fail "$confbad"
    ok=0
    for sl in $slots; do [ "$sl" = "$slot" ] && ok=1; done
    [ "$ok" = 1 ] || fail "refused: slot $slot is not one of: $slots"
    # Slots f, g and h are retired (f by D-73): refused even when a conf file still lists them.
    case $slot in (a | b | c | d | e) ;; (*) fail "refused: slot $slot is retired or unknown; only a b c d e exist" ;; esac
    want=$(conf "REMOTE_CARGO_DIR_$slot" "$HOME/Work/mast-wt-build-$slot") || fail "$confbad"
    d1=$(physical "$dir"); d2=$(physical "$want")
    [ "$sha" != - ] || [ -d "$want" ] || d2=
    [ -n "$d2" ] && [ "$d1" = "$d2" ] || fail "refused: slot $slot must run in $want, not $dir"
    tgt=$(if [ -f "$HOME/Work/mast-slot-$slot.env" ]; then . "$HOME/Work/mast-slot-$slot.env" || exit 1; else CARGO_TARGET_DIR=$HOME/Work/mast-target-$slot; fi; printf %s "${CARGO_TARGET_DIR-}") || fail "$slotbad"
    [ "$tgt" = "$HOME/Work/mast-target-$slot" ] || fail "refused: slot $slot must use CARGO_TARGET_DIR $HOME/Work/mast-target-$slot, its env gives '$tgt'"
fi
if [ "$device" != - ] || [ "$mode" != - ]; then
    # The device lock is held by this launcher until it exits, then by the runner (it inherits the
    # descriptor), so it stays held for the job's whole life. The runner's cargo drops the
    # descriptor (see the runner), so a daemon it leaves behind cannot keep the device locked after
    # the job ends. --device-serial and --quiet-window take it exclusively and --admit shares it,
    # so serial jobs, admitted jobs and quiet windows exclude one another.
    if [ "$device" != - ] || [ "$mode" = quiet ]; then devopt=-x; else devopt=-s; fi
    exec 8> "$devlock"
    if ! flock $devopt -w "${REMOTE_CARGO_DEVICE_WAIT:-10}" 8; then
        if [ "$device" != - ]; then
            fail "device $device busy: $devlock is held by a running job (last claimed by $(holder "$devlock.holder")) or by admitted jobs"
        fi
        fail "refused: $devlock is held: exclusively by a --device-serial job (last claimed by $(holder "$devlock.holder")) or a quiet window ($(holder "$quietlock.holder")), or shared by admitted jobs when this start needs it exclusively"
    fi
fi
if [ "$device" != - ]; then
    # Free space on the filesystem that holds the worktrees and the shared Cargo target.
    read -r fsdev avail fsmnt <<EOF_FS
$(fsinfo "$slot")
EOF_FS
    case $avail in ('' | *[!0-9]*) fail "refused: cannot resolve or measure the filesystem of the slot $slot target ~/Work/mast-target-$slot (dangling link, unmounted disk or df failure)" ;; esac
    if [ "$avail" -lt 15728640 ]; then
        fail "refused: device $device has $((avail / 1048576)) GiB free on $fsmnt (slot $slot target), below the 15 GiB floor"
    fi
    if [ "$avail" -lt 52428800 ]; then
        echo "warning: device $device has $((avail / 1048576)) GiB free on $fsmnt (slot $slot target), below the 50 GiB planning target"
    fi
    echo "$name $device" > "$devlock.holder"
fi
# Every start takes the quiet-window lock, shared, and holds it for the job's life; a quiet window
# takes it exclusively. Plain and --device-serial starts therefore stay out of a window too. The
# runner inherits descriptor 6 and cargo drops it.
exec 6> "$quietlock"
if [ "$mode" = quiet ]; then qopt=-x; else qopt=-s; fi
if ! flock $qopt -w "${REMOTE_CARGO_QUIET_WAIT:-10}" 6; then
    if [ "$mode" = quiet ]; then fail "refused: quiet window needs an idle host: running jobs hold $quietlock"; fi
    fail "refused: a quiet window is open ($(holder "$quietlock.holder")): $quietlock is held exclusively"
fi
# admission <may prune>: count the running jobs, measure the slot target's filesystem and memory,
# and refuse what does not fit. Projected free is the filesystem's free space less a reservation for
# every running job whose target is on it. With <may prune> = 1 (an --admit start, first look) a
# projection below the 50 GiB planning target is not refused or warned about yet: need_prune is set,
# and once the start holds the slot and dir locks it prunes the slot's own build output and calls
# this again with 0, which refuses below the 15 GiB floor and warns below the planning target.
admission() {
    read -r fsdev avail fsmnt <<EOF_FS
$(fsinfo "$slot")
EOF_FS
    running=0; samefs=0
    for jf in "$pfx"*.job; do
        [ -e "$jf" ] || continue
        j=$(cat "$jf" 2>/dev/null || true)
        if busy "$j" && [ "$jf" != "$slotf" ]; then
            running=$((running + 1))
            # Only jobs whose slot target is on this target's filesystem take its disk.
            jslot=${jf#"$pfx"}; jslot=${jslot%.job}
            read -r jdev _ <<EOF_FS
$(fsinfo "$jslot")
EOF_FS
            # An unreadable slot target is counted, to stay on the safe side.
            if [ -z "$jdev" ] || [ "$jdev" = "$fsdev" ]; then samefs=$((samefs + 1)); fi
        fi
    done
    if [ "$mode" = quiet ]; then
        [ "$running" -eq 0 ] || fail "refused: quiet window needs an idle host, $running job(s) running"
    else
        [ "$running" -lt "$max" ] || fail "refused: $running job(s) already run, limit $max"
    fi
    case $avail in ('' | *[!0-9]*) fail "refused: cannot resolve or measure the filesystem of the slot $slot target ~/Work/mast-target-$slot (dangling link, unmounted disk or df failure)" ;; esac
    proj=$((avail - samefs * reserve))
    need_prune=0
    if [ "$1" = 1 ] && [ "$proj" -lt 52428800 ]; then
        need_prune=1
    elif [ "$proj" -lt 15728640 ]; then
        fail "refused: $((avail / 1048576)) GiB free on $fsmnt (slot $slot target), $((proj / 1048576)) GiB after reserving for $samefs running job(s) on it, below the 15 GiB floor${pruned:+ (after pruning slot $slot's own build output)}"
    elif [ "$proj" -lt 52428800 ]; then
        echo "warning: $((proj / 1048576)) GiB projected free on $fsmnt (slot $slot target), below the 50 GiB planning target"
    fi
    mem=$(awk '/^MemAvailable:/ { print $2 }' "${REMOTE_CARGO_MEMINFO:-/proc/meminfo}" 2>/dev/null || true)
    case $mem in ('' | *[!0-9]*) echo "warning: cannot read MemAvailable; the memory check was skipped" ;; (*)
        if [ $((mem - running * jobmem)) -lt "$minmem" ]; then
            fail "refused: MemAvailable $((mem / 1024)) MiB, less $((running * jobmem / 1024)) MiB reserved for $running running job(s), is below the floor"
        fi ;;
    esac
}
need_prune=0 pruned=
if [ "$mode" != - ]; then
    # Admission is serialized so two launchers cannot both count a free place; it is released
    # once this job's slot file is written (or while this start prunes its own slot, see below).
    exec 7> "$admitlock"
    if ! flock -w 10 7; then fail "admission lock timeout"; fi
    if [ "$mode" = admit ]; then admission 1; else admission 0; fi
    # A start that is pruning this slot (below) holds its slot lock for minutes with the admission
    # lock let go. Waiting on that slot lock here would hold the admission lock and time out every
    # other start, so this one fails fast. The marker names the pruning launcher; a dead one is stale.
    if read -r pname ppid 2>/dev/null < "${pfx}$slot.pruning" && kill -0 "$ppid" 2>/dev/null; then
        fail "slot $slot busy: start $pname is pruning its build output"
    fi
fi
exec 9> "${pfx}$slot.lock"
if ! flock -w 10 9; then echo "slot $slot lock timeout"; rm -f "$f.pid"; exit 1; fi
old=$(cat "$slotf" 2>/dev/null || true)
if busy "$old"; then echo "slot $slot busy: $old"; rm -f "$f.pid"; exit 1; fi
# Held until the runner has published its pid and start time, so no other slot name can check this
# directory out, or clear its guard as stale, between this checkout and the job owning the guard.
if ! dir_lock "$dir"; then echo "slot $slot lock timeout: another slot name is starting in $dir"; rm -f "$f.pid"; exit 1; fi
# A fence that arrived while this launcher waited: do not touch the slot.
[ ! -e "$f.claim" ] || fail "refused: the start of $name was fenced off"
if [ "$need_prune" = 1 ]; then
    # Below the planning target: the slot is idle and its slot and dir locks are held, so prune its
    # own build output (desktop-auto-prune.py --admit: incremental caches, stale profiles and
    # surplus build units toward the planning target, debug/ too only below the floor), then measure everything again. The
    # admission lock is let go meanwhile so other starts are not held up; the second look counts
    # whatever they started.
    echo "$name $$" > "${pfx}$slot.pruning"
    exec 7>&-
    pr=${REMOTE_CARGO_PRUNE:-$HOME/.local/libexec/mast/desktop-auto-prune.py}
    echo "note: $((proj / 1048576)) GiB projected free on $fsmnt (slot $slot target), below the 50 GiB planning target: pruning slot $slot's own build output first"
    if [ -f "$pr" ] && command -v python3 >/dev/null 2>&1; then
        (exec 6>&- 8>&-; python3 "$pr" --slot "$slot" --admit \
            --goal-kib $((52428800 + samefs * reserve)) --floor-kib $((15728640 + samefs * reserve))) > /dev/null 2>&1 \
            || echo "note: the admission prune of slot $slot failed (see desktop-auto-prune.log)"
        pruned=1
    else
        echo "note: no prune script at $pr; measuring again without pruning"
    fi
    exec 7> "$admitlock"
    if ! flock -w 30 7; then rm -f "${pfx}$slot.pruning"; fail "admission lock timeout"; fi
    rm -f "${pfx}$slot.pruning"
    admission 0
fi
if [ "$sha" != - ]; then
    # The slot is idle and its lock (descriptor 9) is held from the check above until this job's
    # name is in the slot file, so nothing can move the checkout under a job.
    # The git commands keep descriptor 9: if this launcher is killed, the slot stays locked until
    # they finish, so no later start can build a tree that one of them is still rewriting.
    # Only the slot lock may outlive a killed launcher: the substitution drops the others first.
    msg=$(exec 6>&- 7>&- 8>&-; slot_checkout "$HOME/$repo" "$dir" "$sha" "$slot" "$name" start) || fail "$msg"
    mkdir -p "$HOME/Work" || fail "infrastructure slot-env"
    envf=$HOME/Work/mast-slot-$slot.env
    marker='# managed by mast build_jobs'
    if [ ! -e "$envf" ] || head -n 1 "$envf" | grep -qF "$marker"; then
        { echo "$marker"; echo "CARGO_TARGET_DIR=\$HOME/$target"; echo "CARGO_INCREMENTAL=$incr"; echo "export CARGO_TARGET_DIR CARGO_INCREMENTAL"; } > "$envf.tmp.$$" && mv "$envf.tmp.$$" "$envf" || fail "infrastructure slot-env"
    else
        echo "note: leaving the unmanaged $envf in place"
    fi
    [ ! -e "$f.claim" ] || fail "refused: the start of $name was fenced off"
fi
# Guard a linked-worktree checkout for the job's life (see guard_file); the runner releases it.
if gtry=$(guard_file "$dir"); then
    msg=$(exec 6>&- 7>&- 8>&-; guard_clear "$dir") || fail "$msg"
    (set -C; echo "remote-cargo $name slot=$slot owner=$owner since=$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$gtry") 2>/dev/null \
        || fail "refused: could not take the checkout guard $gtry (a git operation started in $dir)"
    guardf=$gtry
fi
# With the guard held, the checkout must still be the commit asked for: anything else would build
# the wrong tree under a receipt that looks right.
want=
if [ "$sha" != - ]; then
    msg=$(head_check "$HOME/$repo" "$dir" "$sha") || fail "infrastructure slot-checkout-mismatch: $msg"
    want=$(git -C "$dir" rev-parse HEAD)
fi
echo "$owner" > "$f.owner"
echo "$name" > "$slotf"
if [ "$mode" = quiet ]; then echo "$name quiet" > "$quietlock.holder"; fi
exec 9>&- 7>&-
RC_DIR_LOCK=${dlf-} setsid nohup sh -c '
name=$1 slot=$2 dir=$3 mode=$4 guardf=$5 want=$6
shift 6
f=/tmp/$name
# Claim the job. The launcher claims it as abandoned when this runner is too late, so a late
# runner exits here instead of running a job nobody waits for.
(set -C; echo run > "$f.claim") 2>/dev/null || exit 0
# A stop signal reaches the whole group: the job dies and this runner still writes the marker.
trap : TERM
echo $$ > "$f.pid.tmp" && mv "$f.pid.tmp" "$f.pid"
wrapper_path=$PATH
# Slot checkout watch: HEAD and the newest HEAD reflog entry at the start. Any change while the job
# runs (a checkout, reset or update-ref, even back to the same commit) invalidates it: a watcher looks
# every REMOTE_CARGO_WATCH_SECS (15) and stops the job, and the runner looks once more at the end.
head0=$(git -C "$dir" rev-parse HEAD 2>/dev/null) || head0=
# The launcher checked HEAD against the requested commit under the guard; a move since then counts.
[ -z "$want" ] || [ -z "$head0" ] || head0=$want
# Untracked files present at the start (git clean -fd removes them without touching the index or the
# guard). The end check reports any that are gone; ignored files such as build output are not listed.
[ -z "$head0" ] || git -C "$dir" ls-files --others --exclude-standard > "$f.untracked" 2>/dev/null || :
rlog=$(git -C "$dir" rev-parse --path-format=absolute --git-path logs/HEAD 2>/dev/null) || rlog=
last0=$(tail -n 1 "$rlog" 2>/dev/null) || last0=
moved() {
    [ -n "$head0" ] || return 1
    [ ! -e "$f.moved" ] || return 0
    now=$(git -C "$dir" rev-parse HEAD 2>/dev/null) || now=unknown
    last=$(tail -n 1 "$rlog" 2>/dev/null) || last=
    [ "$now" != "$head0" ] || [ "$last" != "$last0" ] || return 1
    {
        echo "slot checkout changed mid-job (was $head0, now $now) in $dir; the result is invalid"
        echo "HEAD reflog entries since the job started (old new who epoch tz action):"
        if [ -n "$last0" ]; then awk -v l="$last0" "f { print } \$0 == l { f = 1 }" "$rlog"; else cat "$rlog"; fi
    } > "$f.moved.tmp" 2>/dev/null && mv "$f.moved.tmp" "$f.moved"
}
# cleaned: the end check for untracked files removed while the job ran (git clean and the like).
cleaned() {
    [ -n "$head0" ] && [ ! -e "$f.moved" ] && [ -s "$f.untracked" ] || return 1
    gone=$(cd "$dir" 2>/dev/null && while IFS= read -r p; do [ -e "$p" ] || [ -L "$p" ] || echo "$p"; done < "$f.untracked")
    [ -n "$gone" ] || return 1
    {
        echo "slot checkout changed mid-job (was $head0, now untracked files removed: $(printf "%s\n" "$gone" | grep -c .)) in $dir; the result is invalid"
        echo "untracked files present at the start and gone at the end (git clean or another tool):"
        printf "%s\n" "$gone" | head -n 20
    } > "$f.moved.tmp" 2>/dev/null && mv "$f.moved.tmp" "$f.moved"
}
# rstart <pid>: a process start time, to tell this runner from a later process with its pid.
rstart() {
    if [ -r "/proc/$1/stat" ]; then
        s=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
        rp=")"
        ( set -- ${s##*"$rp" }; eval "echo \${20}" )
    else
        ps -o lstart= -p "$1" 2>/dev/null | tr -s " "
    fi
}
wpid=
if [ -n "$head0" ]; then
    (
        rst=$(rstart $$)
        while sleep "${REMOTE_CARGO_WATCH_SECS:-15}"; do
            # A runner killed with SIGKILL cannot stop this watcher: leave once it is gone.
            { kill -0 $$ 2>/dev/null && [ "$(rstart $$)" = "$rst" ]; } || exit 0
            if moved; then kill -s TERM -- "-$$" 2>/dev/null; exit 0; fi
        done
    ) 6>&- 8>&- < /dev/null > /dev/null 2>&1 &
    wpid=$!
fi
# Stop the watcher, take the last look, and release the checkout guard of this job.
finish_checkout() {
    if [ -n "$wpid" ]; then kill "$wpid" 2>/dev/null; wait "$wpid" 2>/dev/null; wpid=; fi
    moved || cleaned || true
    rm -f "$f.untracked"
    if [ -n "$guardf" ] && [ -e "$guardf" ]; then
        case $(cat "$guardf" 2>/dev/null) in ("remote-cargo $name "*) rm -f "$guardf" ;; esac
    fi
}
PATH=$HOME/.cargo/bin:$PATH
# tally <ERE>: the count of <ERE> (passed, failed, ...) the run reported. A nextest run counts only
# its last "Summary [...]" line: its FAIL lines repeat in the final summary, and captured test output
# can hold "test result" lines of its own. A plain cargo test run sums the per-binary "test result:"
# lines, and only lines that start with it.
tally() {
    s=$(grep -aE "^ *Summary \[" "$f.log" 2>/dev/null | tail -n 1)
    [ -n "$s" ] || s=$(grep -aE "^test result:" "$f.log" 2>/dev/null)
    t=0
    for n in $(printf "%s\n" "$s" | grep -aoE "[0-9]+ ($1)([;,. )]|\$)" | cut -d" " -f1); do t=$((t + n)); done
    echo $t
}
# The completion receipt lands before the exit marker, so a finished job always has one. Create-once
# (ln), so a stop that already wrote the receipt for a killed job keeps the single receipt.
write_done() {
    {
        echo "name=$name"; echo "slot=$slot"; echo "finished_epoch=$(date +%s)"; echo "exit=$1"
        echo "passed=$(tally passed)"; echo "failed=$(tally failed)"; echo "skipped=$(tally "ignored|skipped")"
        echo "timed_out=$(tally "timed out")"
        echo "head_start=${head0:-none}"
        if [ -e "$f.moved" ]; then echo "checkout=moved"; echo "cargo_exit=${cargo_rc:-none}"; echo "moved=$(head -n 1 "$f.moved")"
            case $(sed -n 2p "$f.moved") in
            (untracked*) by="untracked files removed (git clean or another tool)" ;;
            (*) by=$(tail -n +3 "$f.moved" | tail -n 1 | cut -f 2-) ;;
            esac
            echo "moved_by=${by:-unknown (no HEAD reflog entry since the start)}"
        elif [ -n "$head0" ]; then echo "checkout=unchanged"; else echo "checkout=unwatched"; fi
    } > "$f.done.tmp" && { ln "$f.done.tmp" "$f.done" 2>/dev/null || true; }
    rm -f "$f.done.tmp"
}
save_result() {
    finish_checkout
    r=$1
    if [ -e "$f.moved" ]; then
        { echo; cat "$f.moved"; } >> "$f.log" 2>/dev/null
        case $r in (infrastructure*) ;; (*) cargo_rc=$r; r="infrastructure slot-moved" ;; esac
    fi
    write_done "$r"
    printf "%s\n" "$r" > "$f.exit.tmp" &&
        PATH=$wrapper_path mv "$f.exit.tmp" "$f.exit"
}
setup_failed() { save_result "infrastructure $setup"; }
run_logged() {
    (
        # Keep the setup stage through fatal errors in a sourced env file.
        setup=slot-env
        trap setup_failed 0
        envf=$HOME/Work/mast-slot-$slot.env
        if [ -e "$envf" ] || [ -L "$envf" ]; then
            [ -f "$envf" ] && [ -r "$envf" ] || exit 1
            . "$envf" || exit 1
        else
            CARGO_TARGET_DIR=$HOME/Work/mast-target-$slot
            export CARGO_TARGET_DIR
            # No slot env: keep the safe default of no incremental compilation outside slot a.
            if [ "$mode" != - ] && [ "$slot" != a ]; then CARGO_INCREMENTAL=0; export CARGO_INCREMENTAL; fi
        fi
        # With a slot env, every slot takes CARGO_INCREMENTAL from it (written by --checkout <0|1>);
        # outside slot a an env that leaves it unset still means 0.
        if [ "$mode" != - ] && [ "$slot" != a ]; then : "${CARGO_INCREMENTAL:=0}"; export CARGO_INCREMENTAL; fi
        if [ "$mode" != - ]; then
            : "${CARGO_BUILD_JOBS:=6}" "${NEXTEST_TEST_THREADS:=6}" "${RUST_TEST_THREADS:=6}"
            export CARGO_BUILD_JOBS NEXTEST_TEST_THREADS RUST_TEST_THREADS
        fi
        # sccache evicts least recently used entries down to this size. A server reads the size when
        # it starts and counts only its own writes, so the five per-slot servers sharing one cache
        # dir do not hold it to one cap on their own: desktop-auto-prune.py trims the whole dir to
        # the cap at every job end and every timer run. A slot env that sets its own size keeps it.
        : "${SCCACHE_CACHE_SIZE:=20G}"
        export SCCACHE_CACHE_SIZE
        # An sccache server outlives the job that starts it and is shared by every job on its port,
        # so it must never inherit a job TMPDIR (below). Start it here, if it is not running yet,
        # with a fixed one; when it already runs, --start-server fails and changes nothing.
        case ${RUSTC_WRAPPER:-} in
        (*sccache*)
            setup=sccache
            sc_tmp=$HOME/.cache/sccache-tmp
            mkdir -p "$sc_tmp" || exit 1
            TMPDIR=$sc_tmp "$RUSTC_WRAPPER" --start-server < /dev/null > /dev/null 2>&1 3>&- 4>&- 6>&- 7>&- 8>&- 9>&- || :
            ;;
        esac
        # Test fixtures go under the slot target, not /tmp: a full engine run creates enough fixture
        # directories to exhaust the /tmp inodes. The TMPDIR of a slot is <target>/rc-tmp, one per slot
        # and never removed: an sccache server a job starts outlives it and keeps the TMPDIR it was
        # started with, so a per-job directory removed at job end broke every later compile through
        # that server ("sccache: Failed to create temp dir"). Fixtures a test leaks (a killed or
        # panicked run) are cleared after a day.
        # Only in a target that already exists (links followed): never create the target, which
        # through a dangling link would write onto whatever disk is under the missing mount.
        if [ -n "${CARGO_TARGET_DIR:-}" ] && [ -d "$CARGO_TARGET_DIR" ]; then
            setup=tmpdir
            TMPDIR=$CARGO_TARGET_DIR/rc-tmp
            mkdir -p "$TMPDIR" || exit 1
            find "$TMPDIR" -mindepth 1 -maxdepth 1 -mtime +1 -exec rm -rf {} + 2>/dev/null || :
            printf "%s\n" "$TMPDIR" > "$f.tmpdir"
            export TMPDIR
        fi
        setup=cwd
        cd "$dir" || exit 1
        # A symlinked slot target (mast-target-a..c point at /mnt/rust-builds): record the link so
        # the runner can put it back if the job removes it, and run a cargo clean against the
        # directory it resolves to, so the build output goes and the link stays (cargo clean
        # through a link deletes the link and leaves the output).
        if [ -n "${CARGO_TARGET_DIR:-}" ] && [ -L "$CARGO_TARGET_DIR" ]; then
            treal=$(readlink -f "$CARGO_TARGET_DIR") || treal=
            printf "%s\n%s\n%s\n" "$CARGO_TARGET_DIR" "$(readlink "$CARGO_TARGET_DIR")" "$treal" > "$f.tlink"
            if [ -n "$treal" ] && is_clean "$@"; then
                echo "remote-cargo: cargo clean runs against $treal, the directory the slot target link $CARGO_TARGET_DIR points at"
                CARGO_TARGET_DIR=$treal
                export CARGO_TARGET_DIR
            fi
        fi
        if [ -z "${MAST_USAGE_BUILD_REVISION:-}" ] && [ -f scripts/build-revision.sh ]; then
            MAST_USAGE_BUILD_REVISION=$(sh scripts/build-revision.sh) || MAST_USAGE_BUILD_REVISION=
            [ -n "$MAST_USAGE_BUILD_REVISION" ] && export MAST_USAGE_BUILD_REVISION
        fi
        setup=cargo-unavailable
        command -v "$1" >/dev/null 2>&1 || exit 1
        trap - 0
        exec "$@"
    ) 8>&- 6>&- >&5 2>&1 5>&-
    rc=$?
    relink
    # A cargo clean empties the target, rc-tmp with it: make it again for the sccache server that
    # may hold it as its TMPDIR (see run_logged), only where the target itself still exists.
    if [ -s "$f.tmpdir" ]; then
        jt=$(cat "$f.tmpdir")
        case $jt in (*/rc-tmp) [ -d "${jt%/rc-tmp}" ] && mkdir -p "$jt" ;; esac
        rm -f "$f.tmpdir"
    fi
    # Keep numeric process markers readable by earlier wrappers.
    [ -e "$f.exit" ] || save_result "$rc"
    return 0
}
# is_clean cargo <args>: whether the cargo subcommand is clean (after a +toolchain and global options).
is_clean() {
    shift
    while [ "$#" -gt 0 ]; do
        case $1 in
        (+* | -*=*) ;;
        (--color | --config | -Z | -C) [ "$#" -ge 2 ] && shift ;;
        (-*) ;;
        (*) [ "$1" = clean ]; return ;;
        esac
        shift
    done
    return 1
}
# relink: put back a slot target link the job removed, pointing where it did at the start, and make
# its directory again when a cargo clean removed it (mkdir without -p: never into a bare mount point).
relink() {
    [ -s "$f.tlink" ] || return 0
    { read -r tlnk; read -r tdest; read -r treal; } < "$f.tlink"
    rm -f "$f.tlink"
    if [ -n "$treal" ] && [ ! -e "$treal" ] && mkdir "$treal" 2>/dev/null; then
        echo "remote-cargo: made $treal again (emptied by the job)" >> "$f.log"
    fi
    if [ -n "$tlnk" ] && [ -n "$tdest" ] && [ ! -L "$tlnk" ] && [ ! -e "$tlnk" ] && ln -s "$tdest" "$tlnk" 2>/dev/null; then
        echo "remote-cargo: restored the slot target link $tlnk -> $tdest (the job removed it)" >> "$f.log"
    fi
}
if ! run_logged "$@" 5>"$f.log"; then
    save_result "infrastructure log"
fi
# The result is out (exit marker written). For a slot job, prune the slot while it is free:
# desktop-auto-prune.py --job-end trims the shared sccache dir to its cap and, when the volume is
# under the prune trigger, deletes the slot'"'"'s incremental caches, stale profiles and build units
# this job did not use (debug/ only below the critical level). It takes the slot lock and then the
# checkout dir lock (RC_DIR_LOCK) itself, without waiting, and moves output aside under them: a
# start that already holds them prunes on admission instead. The quiet-window and device locks are
# let go first, so the job holds them no longer than before.
if [ "$mode" != - ]; then
    exec 6>&- 8>&-
    pr=${REMOTE_CARGO_PRUNE:-$HOME/.local/libexec/mast/desktop-auto-prune.py}
    if [ -f "$pr" ] && command -v python3 >/dev/null 2>&1; then
        python3 "$pr" --slot "$slot" --job-end "$name" ${RC_DIR_LOCK:+--dir-lock "$RC_DIR_LOCK"} > /dev/null 2>&1 < /dev/null || :
    fi
fi
' sh "$name" "$slot" "$dir" "$mode" "$guardf" "$want" "$@" 4>&- > /dev/null 2>&1 < /dev/null &
i=0
while [ "$(cat "$f.pid")" = "$$" ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
if [ "$(cat "$f.pid")" = "$$" ]; then
    if (set -C; echo abandoned > "$f.claim") 2>/dev/null; then
        echo "infrastructure runner did not start"; guard_release "$guardf" "$name"; rm -f "$f.pid" "$slotf"; exit 1
    fi
    # The runner claimed the job just now: give it a moment to publish its pid.
    i=0
    while [ "$(cat "$f.pid")" = "$$" ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
    if [ "$(cat "$f.pid")" = "$$" ]; then
        echo "runner started late and has not published its pid; the name stays in use and the job may still run, so check it with status"
        exit 1
    fi
fi
starttime "$(cat "$f.pid")" > "$f.start.tmp" && mv "$f.start.tmp" "$f.start"
# The runner now counts as alive, so its guard is safe from guard_clear: free the directory.
exec 4>&-
# The target the runner's cargo uses: the slot env's, else the slot default (as in run_logged).
if [ -z "${tgt:-}" ]; then
    tgt=$(if [ -f "$HOME/Work/mast-slot-$slot.env" ]; then . "$HOME/Work/mast-slot-$slot.env" >/dev/null 2>&1 || true; else CARGO_TARGET_DIR=$HOME/Work/mast-target-$slot; fi; printf %s "${CARGO_TARGET_DIR-}") || tgt=
fi
{
    echo "name=$name"; echo "slot=$slot"; echo "target=${tgt:-${CARGO_TARGET_DIR:-unset}}"
    echo "sha=$(git -C "$dir" rev-parse HEAD 2>/dev/null || echo unknown)"
    echo "pid=$(cat "$f.pid")"; echo "started_epoch=$(date +%s)"; echo "selected=$selected"; echo "guard=${guardf:-none}"; echo "command=$*"
} > "$f.receipt.tmp" && mv "$f.receipt.tmp" "$f.receipt"
echo "started $name pid $(cat "$f.pid") slot $slot log $f.log"
EOF
)

WAIT=$(cat <<'EOF'
name=$1 secs=$2
f=/tmp/$name
if [ ! -e "$f.pid" ] && [ ! -e "$f.exit" ]; then echo "unknown job: $name"; exit 2; fi
report() {
    if [ -f "$f.log" ]; then
        grep -aE '^error|^ *FAIL |FAILED|panicked|^slot checkout changed' "$f.log" | cut -c1-200 | head -n 26 || true
        grep -aE 'test result|Summary' "$f.log" | cut -c1-200 | tail -n 4 || true
        echo "--- tail"
        tail -n 5 "$f.log" | cut -c1-200
    fi
}
i=0
while [ ! -e "$f.exit" ]; do
    if ! alive "$name"; then
        [ -e "$f.exit" ] && break
        lost_receipt "$name"; echo "died without exit marker"; report; exit 125
    fi
    if [ "$i" -ge "$secs" ]; then echo "timeout after ${secs}s, still running"; report; exit 124; fi
    sleep 1
    i=$((i + 1))
done
result=$(job_result "$f")
printf '%s\n' "$result"
report
[ "$result" = "exit 0" ]
EOF
)

# select [--checkout <repo> <sha> ...] <dir> <slot> <expected|-> cargo ...: run a test-listing command
# in the slot checkout and count its non-blank stdout lines. The count is taken under the slot lock,
# after the checkout, so it describes the tree a start at that SHA would build. Refuses a failing
# command, zero tests, a count that differs from <expected>, or a busy slot when it has to check out.
# Prints "selected <n>" on success.
SELECT=$(cat <<'EOF'
dir=$1 slot=$2 expected=$3 repo=$4 sha=$5
shift 5
pfx=${REMOTE_CARGO_SLOT_PREFIX:-/tmp/remote-cargo-slot-}
case $dir in (/*) ;; (*) dir=$HOME/$dir ;; esac
exec 9> "$pfx$slot.lock"
flock -w 10 9 || { echo "refused: slot $slot lock timeout"; exit 1; }
if [ "$sha" != - ]; then
    old=$(cat "$pfx$slot.job" 2>/dev/null || true)
    if [ -n "$old" ] && [ ! -e "/tmp/$old.exit" ] && alive "$old"; then echo "refused: slot $slot busy: $old"; exit 1; fi
    # Held through the listing: no start under another slot name can move this directory meanwhile.
    dir_lock "$dir" || { echo "refused: slot $slot lock timeout: another slot name is starting in $dir"; exit 1; }
    msg=$(slot_checkout "$HOME/$repo" "$dir" "$sha" "$slot" - select) || { echo "refused: ${msg#refused: }"; exit 1; }
    msg=$(head_check "$HOME/$repo" "$dir" "$sha") || { echo "refused: $msg"; exit 1; }
fi
[ -d "$dir" ] || { echo "refused: no such directory on host: $dir"; exit 1; }
out=$(mktemp "${TMPDIR:-/tmp}/rc-select.XXXXXX") || { echo "infrastructure select"; exit 1; }
PATH=$HOME/.cargo/bin:$PATH
if ! ( cd "$dir" || exit 1
       envf=$HOME/Work/mast-slot-$slot.env
       if [ -f "$envf" ]; then . "$envf" || exit 1; fi
       "$@" > "$out" 2>/dev/null ); then
    rm -f "$out"; echo "refused: the selection command failed"; exit 1
fi
n=$(grep -c . "$out" || true)
rm -f "$out"
if [ "$sha" != - ]; then
    msg=$(head_check "$HOME/$repo" "$dir" "$sha") || { echo "refused: the checkout moved during the listing: $msg"; exit 1; }
fi
if [ "$n" -eq 0 ]; then echo "refused: the selection lists zero tests"; exit 1; fi
if [ "$expected" != - ] && [ "$n" != "$expected" ]; then echo "refused: selection lists $n tests, expected $expected"; exit 1; fi
echo "selected $n"
EOF
)

# receipt <name>: print the start and completion receipts. consume <name> <who>: print the completion
# receipt once and durably mark it consumed (create-once via ln, so a replay or a second wake sees
# "already consumed" with exit 3 and nothing is delivered twice).
# audit <dir> <slot> <entries>: who holds and who moved a slot checkout.
AUDIT=$(cat <<'EOF'
dir=$1 slot=$2 n=$3
case $dir in (/*) ;; (*) dir=$HOME/$dir ;; esac
[ -d "$dir" ] || { echo "no such directory on host: $dir"; exit 2; }
gf=$(guard_file "$dir") || gf=
if [ -n "$gf" ] && [ -e "$gf" ]; then echo "guard: $(cat "$gf")"; else echo "guard: none"; fi
echo "job file: $(cat "${REMOTE_CARGO_SLOT_PREFIX:-/tmp/remote-cargo-slot-}$slot.job" 2>/dev/null || echo none)"
echo "HEAD moves, newest first (! = not made by remote-cargo):"
git -C "$dir" reflog -n "$n" --date=iso-strict --format="%gd %h %gs" 2>/dev/null | while IFS= read -r line; do
    case $line in (*" remote-cargo "*) echo "  $line" ;; (*) echo "! $line" ;; esac
done
lf=${REMOTE_CARGO_CHECKOUT_LOG:-$HOME/Work/mast-slot-checkouts.log}
echo "checkout log $lf, slot $slot:"
grep -F " slot=$slot " "$lf" 2>/dev/null | tail -n "$n" | sed "s/^/  /"
exit 0
EOF
)

RECEIPT=$(cat <<'EOF'
f=/tmp/$1
[ -e "$f.receipt" ] || [ -e "$f.done" ] || { echo "unknown job: $1"; exit 2; }
if [ -e "$f.receipt" ]; then sed "s/^/start./" "$f.receipt"; fi
if [ -e "$f.done" ]; then sed "s/^/done./" "$f.done"; else echo "done: pending"; fi
if [ -e "$f.consumed" ]; then echo "consumed: $(cat "$f.consumed")"; fi
EOF
)
CONSUME=$(cat <<'EOF'
f=/tmp/$1 who=$2
[ -e "$f.done" ] || { echo "no completion receipt for $1"; exit 2; }
echo "$who $(date +%s)" > "$f.consumed.tmp.$$" || exit 1
if ln "$f.consumed.tmp.$$" "$f.consumed" 2>/dev/null; then
    rm -f "$f.consumed.tmp.$$"
    sed "s/^/done./" "$f.done"
else
    rm -f "$f.consumed.tmp.$$"
    echo "already consumed: $(cat "$f.consumed")"; exit 3
fi
EOF
)

STATUS=$(cat <<'EOF'
f=/tmp/$1
if [ -e "$f.exit" ]; then job_result "$f"; exit 0; fi
if [ ! -e "$f.pid" ]; then echo unknown; exit 1; fi
if alive "$1"; then echo running; exit 0; fi
# The runner writes the marker before it exits: a job that finished since the check above has one now.
if [ -e "$f.exit" ]; then job_result "$f"; exit 0; fi
lost_receipt "$1"; echo died; exit 1
EOF
)

# The claim file is the one atomic decision about whether a job ever runs: the runner creates it
# with "run" before it runs anything, and creating it first with "abandoned" stops every runner,
# including one whose start has not reached the host yet (start refuses a claimed name).
FENCE=$(cat <<'EOF'
f=/tmp/$1
if [ -e "$f.exit" ]; then job_result "$f"; exit 0; fi
if (set -C; echo abandoned > "$f.claim") 2>/dev/null; then echo fenced; exit 0; fi
[ -e "$f.claim" ] || { echo "cannot write $f.claim"; exit 1; }
if [ "$(cat "$f.claim")" = abandoned ]; then echo fenced; else echo started; fi
EOF
)

STOP=$(cat <<'EOF'
name=$1
f=/tmp/$name
finished() {
    [ -e "$f.exit" ] || return 1
    echo "already finished: $(job_result "$f")"
    exit 0
}
not_running() {
    finished
    echo "not running: it died without an exit marker"
    exit 1
}
finished
if [ ! -e "$f.pid" ]; then echo "unknown job: $name"; exit 2; fi
# alive reads the PID into p. Keep that verified PID for the group check.
alive "$name" || not_running
if [ ! -s "$f.start" ]; then
    finished
    echo "refusing: no recorded start time to tell pid $p from a reused one"
    exit 1
fi
g=$(ps -o pgid= -p "$p" 2>/dev/null | tr -d ' ')
finished
[ "$(starttime "$p")" = "$(cat "$f.start")" ] || not_running
if [ "$g" != "$p" ]; then echo "refusing: pid $p does not lead its own process group"; exit 1; fi
# The runner leads the job's own session, so this reaches the job and nothing else.
kill -s TERM -- "-$p" 2>/dev/null || true
i=0
while [ ! -e "$f.exit" ] && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i + 1)); done
if [ -e "$f.exit" ]; then echo "stopped: $(job_result "$f")"; exit 0; fi
# TERM was not enough: kill the group, then write the marker the runner can no longer write.
kill -s KILL -- "-$p" 2>/dev/null || true
sleep 1
if [ ! -e "$f.exit" ]; then
    exit_receipt "$name" 137
    echo 137 > "$f.exit.tmp" && mv "$f.exit.tmp" "$f.exit"
fi
echo "killed: $(job_result "$f")"
EOF
)

valid() { # valid <value> <extra allowed chars>
    case $1 in '' | *[!A-Za-z0-9_$2-]*) return 1 ;; esac
}

[ "$#" -ge 1 ] || usage
cmd=$1
shift
# --device-serial applies to start only, and comes right after it. Without it a start takes no
# device lock and checks no free space, as before.
device=-
mode=-
owner=macbook
selected=-
repo=- sha=- target=- incr=-
while [ "$cmd" = start ] || [ "$cmd" = select ]; do
    case ${1-} in
    --device-serial | --admit | --quiet-window | --owner | --selected)
        [ "$cmd" = start ] || usage ;;
    esac
    case ${1-} in
    --device-serial)
        [ "$#" -ge 2 ] && [ "$device" = - ] || usage
        device=$2
        valid "$device" . && [ "$device" != - ] || usage
        shift 2 ;;
    --admit) [ "$mode" = - ] || usage; mode=admit; shift ;;
    --quiet-window) [ "$mode" = - ] || usage; mode=quiet; shift ;;
    --owner)
        [ "$#" -ge 2 ] || usage
        owner=$2
        valid "$owner" . && [ "$owner" != - ] || usage
        shift 2 ;;
    --selected)
        [ "$#" -ge 2 ] || usage
        case $2 in '' | *[!0-9]* | 0) usage ;; esac
        selected=$2
        shift 2 ;;
    --checkout)
        [ "$#" -ge 5 ] && [ "$sha" = - ] || usage
        repo=$2 sha=$3 target=$4 incr=$5
        for rel in "$repo" "$target"; do
            valid "$rel" ./ || usage
            case $rel in /* | -* | *..*) usage ;; esac
        done
        case $sha in *[!0-9a-fA-F]*) usage ;; esac
        [ "${#sha}" -ge 7 ] || usage
        case $incr in 0 | 1) ;; *) usage ;; esac
        shift 5 ;;
    *) break ;;
    esac
done
[ "$device" = - ] || [ "$mode" = - ] || usage
[ "$#" -ge 1 ] || usage
host=$1
case $host in -* | '') usage ;; esac
shift
[ "$#" -ge 1 ] || usage
case $cmd in
start)
    [ "$#" -ge 4 ] || usage
    dir=$1 slot=$2 name=$3
    shift 3
    [ "$1" = -- ] && [ "$#" -ge 2 ] || usage
    shift
    valid "$slot" '' && valid "$name" . || usage
    # The host runs what follows `--`, and an approval rule can only match the text of this call,
    # so the script itself keeps that to cargo, plus the release-test runner checked out in the
    # worktree (it runs only cargo and the repository's own scripts, like `cargo run` would).
    case $1 in
    cargo | scripts/run_release_tests.sh) ;;
    *) echo "only a cargo command (or scripts/run_release_tests.sh) runs on the build host" >&2; exit 2 ;;
    esac
    run_remote "$host" "$START" "$dir" "$slot" "$name" "$device" "$mode" "$repo" "$sha" "$target" "$incr" "$owner" "$selected" "$@"
    ;;
wait)
    [ "$#" -eq 2 ] || usage
    valid "$1" . || usage
    amount=${2%s}
    case $amount in '' | *[!0-9]*) usage ;; esac
    if [ "$amount" = "$2" ]; then secs=$((amount * 60)); else secs=$amount; fi
    run_remote "$host" "$WAIT" "$1" "$secs"
    ;;
status)
    [ "$#" -eq 1 ] || usage
    valid "$1" . || usage
    run_remote "$host" "$STATUS" "$1"
    ;;
fence)
    [ "$#" -eq 1 ] || usage
    valid "$1" . || usage
    run_remote "$host" "$FENCE" "$1"
    ;;
select)
    [ "$#" -ge 5 ] || usage
    dir=$1 slot=$2 expected=$3
    valid "$slot" '' || usage
    case $expected in -) ;; '' | *[!0-9]* | 0) usage ;; esac
    shift 3
    [ "$1" = -- ] && [ "$#" -ge 2 ] || usage
    shift
    [ "$1" = cargo ] || { echo "only a cargo command runs on the build host" >&2; exit 2; }
    run_remote "$host" "$SELECT" "$dir" "$slot" "$expected" "$repo" "$sha" "$@"
    ;;
audit)
    [ "$#" -eq 2 ] || [ "$#" -eq 3 ] || usage
    valid "$2" '' || usage
    entries=${3:-20}
    case $entries in '' | *[!0-9]* | 0) usage ;; esac
    run_remote "$host" "$AUDIT" "$1" "$2" "$entries"
    ;;
receipt)
    [ "$#" -eq 1 ] || usage
    valid "$1" . || usage
    run_remote "$host" "$RECEIPT" "$1"
    ;;
consume)
    [ "$#" -eq 2 ] || usage
    valid "$1" . && valid "$2" . || usage
    run_remote "$host" "$CONSUME" "$1" "$2"
    ;;
stop)
    [ "$#" -eq 1 ] || usage
    valid "$1" . || usage
    run_remote "$host" "$STOP" "$1"
    ;;
*) usage ;;
esac
