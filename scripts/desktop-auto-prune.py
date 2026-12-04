#!/usr/bin/env python3
"""Free disk on the desktop build volume by deleting build output from idle slot targets.

Usage: scripts/desktop-auto-prune.py [--dry-run] [--min-free-gib 100] [--target-free-gib 200]
                                     [--home-min-free-gib 100] [--home-target-free-gib 150]

Runs from a systemd --user timer on the desktop every 10 minutes (scripts/systemd/). It checks two
volumes in turn, each with its own thresholds (slot policy D-73: slots a b c build on
/mnt/rust-builds by default, the overflow slots d and e keep their targets on /home):
  - /mnt/rust-builds (--slots, default a-e; f is retired; --min-free-gib 100, --target-free-gib 200),
  - /home (--home-slots, default "d e"; --home-min-free-gib 100, --home-target-free-gib 150).
A volume with at least its minimum free is left alone. Otherwise the run walks that volume's slot
targets ~/Work/mast-target-<slot>, biggest first, and stops as soon as its target is free, checking
after every directory it deletes. A slot is pruned only on the volume its target really resolves to,
so a slot listed for both is handled once. A slot is skipped, and left untouched, when:
  - its remote-cargo slot lock (/tmp/remote-cargo-slot-<slot>.lock) or ~/Work/mast-slot-<slot>.lock
    is held (non-blocking flock; every remote-cargo start takes the former while it launches, and
    so does any wrapper that holds it on purpose; a plain ssh cargo or ui-flow run does not, which
    is what the process, mtime and Cargo lock checks are for),
  - the job recorded in /tmp/remote-cargo-slot-<slot>.job is still running (remote-cargo releases the
    slot lock once a job has started, so the lock alone does not prove the slot idle),
  - any process except an sccache server has its cwd in the target or the slot checkout
    ~/Work/mast-wt-build-<slot>, or has CARGO_TARGET_DIR pointing into the target,
  - its build output was modified within the quiet window, which shrinks as the volume fills
    (measured before each delete): --quiet-minutes (30) with at least --tight-free-gib (50) free,
    --tight-quiet-minutes (10) below that, and below --critical-free-gib (25) only the hard checks
    in this list plus a --critical-quiet-minutes (2) floor; a fixed 30 minutes let back-to-back jobs
    keep every slot "recent" while the volume ran down to 11 GiB, or
  - Cargo's own .cargo-lock/.cargo-build-lock in a profile it would delete is held.
The process scan runs again after Cargo's locks are taken, right before the rename, so a cargo that
started (and is now waiting on .cargo-lock) during the checks is seen and the slot skipped.
Only build output is deleted: debug/, the incremental/ cache of other profiles, and whole profile
dirs (a dir with .fingerprint/ or .cargo-lock) untouched for --stale-profile-hours. Never source,
worktrees, .git, ui-flow/ui-preview output, or anything outside the mast-target-<slot> dirs. One
directory at a time (incremental caches first, then stale profiles, then debug/), with the locks
held and the checks passed, it is renamed to .auto-prune-trash-* inside the same target (instant),
the locks are released, then the trash is deleted, so a start waiting on the slot lock (10 s) is not
held up. Sizes for --dry-run are measured after the locks are released. An OSError in one slot is
logged and the run moves on to the next slot.
After each delete the filesystem is synced (sync -f) before free space is measured again, because
btrfs (/home) only returns freed extents at its next commit.
Every run appends to /mnt/rust-builds/desktop-auto-prune.log, rotated to .log.1 at 256 KiB; when
/mnt/rust-builds is not mounted it logs to ~/.local/state/mast/desktop-auto-prune.log instead (never
into the bare mount point), refuses the /mnt pass, still runs the /home pass, and exits 1. The unit
therefore does not require the /mnt mount.

Install on the desktop (from the laptop, through `ssh -o BatchMode=yes desktop` only): copy this file
and prune-cargo-target.py to ~/.local/libexec/mast/, the two units in scripts/systemd/ to
~/.config/systemd/user/, then `systemctl --user daemon-reload` and
`systemctl --user enable --now desktop-auto-prune.timer`.
"""
import argparse
import fcntl
import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

GIB_KIB = 1024 * 1024
HOME = Path(os.environ.get("MAST_PRUNE_HOME", str(Path.home())))
ROOT = Path(os.environ.get("MAST_PRUNE_ROOT", "/mnt/rust-builds"))
HOME_ROOT = Path(os.environ.get("MAST_PRUNE_HOME_ROOT", "/home"))
SLOT_PREFIX = os.environ.get("REMOTE_CARGO_SLOT_PREFIX", "/tmp/remote-cargo-slot-")
JOB_DIR = Path(os.environ.get("MAST_PRUNE_JOB_DIR", "/tmp"))
RUN_LOCK = os.environ.get("MAST_PRUNE_RUN_LOCK", "/tmp/desktop-auto-prune.lock")
FALLBACK_LOG = HOME / ".local/state/mast/desktop-auto-prune.log"


def log_path():
    """The log on the build volume, or under ~/.local/state when that volume is not mounted, so a
    missing disk never gets a log written into its bare mount point."""
    if os.environ.get("MAST_PRUNE_LOG"):
        return Path(os.environ["MAST_PRUNE_LOG"])
    if os.environ.get("MAST_PRUNE_ROOT") or os.path.ismount(ROOT):
        return ROOT / "desktop-auto-prune.log"
    return FALLBACK_LOG
LOG_MAX_BYTES = 256 * 1024
TRASH = ".auto-prune-trash-"
PROFILE_MARKERS = (".fingerprint", ".cargo-lock")
CARGO_LOCKS = (".cargo-lock", ".cargo-build-lock")


def _load_prune():
    spec = importlib.util.spec_from_file_location(
        "prune_cargo_target", Path(__file__).resolve().parent / "prune-cargo-target.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


_prune = _load_prune()
free_kib = _prune.free_kib
remove = _prune.remove


class Log:
    def __init__(self, path, dry_run):
        self.path = path
        self.lines = []
        self.tag = " [dry-run]" if dry_run else ""

    def __call__(self, message):
        line = f"{time.strftime('%Y-%m-%dT%H:%M:%S%z')}{self.tag} {message}"
        self.lines.append(line)
        print(line, flush=True)

    def flush(self):
        try:
            if self.path.exists() and self.path.stat().st_size > LOG_MAX_BYTES:
                os.replace(self.path, self.path.with_name(self.path.name + ".1"))
            self.path.parent.mkdir(parents=True, exist_ok=True)
            with open(self.path, "a", encoding="utf-8") as out:
                out.write("\n".join(self.lines) + "\n")
        except OSError as error:
            print(f"cannot write {self.path}: {error}", file=sys.stderr)


def gib(kib):
    return f"{kib / GIB_KIB:.1f}G"


def du_kib(path):
    run = subprocess.run(["du", "-sk", "--", str(path)], capture_output=True, text=True)
    try:
        return int(run.stdout.split()[0])
    except (IndexError, ValueError):
        return 0


def try_lock(path, create):
    """A held non-blocking exclusive flock on path, None when another holder has it, or
    "absent" when the file does not exist and create is False."""
    if not create and not os.path.exists(path):
        return "absent"
    handle = open(path, "a")
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        handle.close()
        return None
    return handle


def starttime(pid):
    """Field 22 of /proc/<pid>/stat, as remote-cargo.sh records it in <name>.start."""
    with open(f"/proc/{pid}/stat", encoding="utf-8", errors="replace") as stat:
        text = stat.read()
    return text.rsplit(")", 1)[1].split()[19]


def job_running(slot):
    """Mirror of remote-cargo.sh busy/alive for the job recorded in the slot file."""
    try:
        name = Path(f"{SLOT_PREFIX}{slot}.job").read_text().strip()
    except FileNotFoundError:
        return None
    if not name or (JOB_DIR / f"{name}.exit").exists():
        return None
    try:
        pid = int((JOB_DIR / f"{name}.pid").read_text().strip())
        os.kill(pid, 0)
    except (FileNotFoundError, ValueError, ProcessLookupError):
        return None
    except PermissionError:
        return name
    start = JOB_DIR / f"{name}.start"
    if start.exists() and start.stat().st_size > 0:
        try:
            if starttime(pid) != start.read_text().strip():
                return None
        except (OSError, IndexError):
            return None
    return name


def inside(path, roots):
    return any(path == root or path.startswith(root + "/") for root in roots)


def busy_processes(target_roots, cwd_roots):
    """Processes, other than sccache servers and this one, using the slot."""
    found = []
    me = os.getpid()
    for entry in os.listdir("/proc"):
        if not entry.isdigit() or int(entry) == me:
            continue
        try:
            comm = Path(f"/proc/{entry}/comm").read_text().strip()
        except OSError:
            continue
        if comm.startswith("sccache"):
            continue
        why = None
        try:
            cwd = os.path.realpath(os.readlink(f"/proc/{entry}/cwd"))
            if inside(cwd, target_roots + cwd_roots):
                why = f"cwd {cwd}"
        except OSError:
            pass
        if why is None:
            try:
                environ = Path(f"/proc/{entry}/environ").read_bytes().split(b"\0")
            except OSError:
                environ = []
            for item in environ:
                if item.startswith(b"CARGO_TARGET_DIR="):
                    value = os.path.realpath(os.path.expanduser(item[17:].decode(errors="replace")))
                    if inside(value, target_roots):
                        why = f"CARGO_TARGET_DIR {value}"
                    break
        if why:
            found.append(f"pid {entry} ({comm}) {why}")
    return found


def newest_mtime(paths):
    newest = 0.0
    for path in paths:
        try:
            newest = max(newest, path.lstat().st_mtime)
        except FileNotFoundError:
            pass
    return newest


def profile_activity(profile):
    """Newest change Cargo makes in a profile. The profile dir's own mtime is left out: moving its
    incremental/ aside changes it, and every build also touches deps/ and .fingerprint/."""
    return newest_mtime([profile / sub for sub in
                         ("deps", ".fingerprint", "build", "incremental", "examples",
                          ".cargo-lock", ".cargo-build-lock")])


def profiles(target):
    return sorted(child for child in target.iterdir()
                  if child.is_dir() and not child.is_symlink() and not child.name.startswith(TRASH)
                  and any((child / marker).exists() for marker in PROFILE_MARKERS))


def plan_slot(target, now, stale_seconds):
    """The build output dirs to delete in this target, cheapest to lose first, each with the profile
    dir whose Cargo locks must be held while it goes."""
    incremental, stale, debug = [], [], []
    for profile in profiles(target):
        if profile.name == "debug":
            debug.append((profile, profile))
        elif now - profile_activity(profile) > stale_seconds:
            stale.append((profile, profile))
        elif (profile / "incremental").is_dir():
            incremental.append((profile / "incremental", profile))
    if not debug and (target / "debug").is_dir():
        # A debug dir without Cargo markers (a half-deleted one) is still build output.
        debug.append((target / "debug", None))
    return incremental + stale + debug


def resolve_slot(slot, root):
    """The real target dir of a slot, refused unless it is mast-target-<slot> on the root volume."""
    link = HOME / "Work" / f"mast-target-{slot}"
    if not link.exists():
        return None, f"{link} does not exist"
    real = Path(os.path.realpath(link))
    if real.name != f"mast-target-{slot}" or not str(real).startswith(str(root) + "/"):
        return None, f"{link} resolves to {real}, not a mast-target-{slot} under {root}"
    if real.stat().st_dev != root.stat().st_dev:
        return None, f"{real} is not on the {root} volume"
    return real, None


def slot_users(slot, target):
    return busy_processes([str(target), str(HOME / "Work" / f"mast-target-{slot}")],
                          [os.path.realpath(HOME / "Work" / f"mast-wt-build-{slot}")])


def quiet_minutes(free, args):
    """The quiet window for a volume with `free` KiB free: shorter the fuller it is."""
    if free < args.critical_free_gib * GIB_KIB:
        return args.critical_quiet_minutes
    if free < args.tight_free_gib * GIB_KIB:
        return min(args.quiet_minutes, args.tight_quiet_minutes)
    return args.quiet_minutes


def claim_next(slot, target, root, args, log, name):
    """With every check passed and the locks held, move the next doomed dir aside. Returns
    (original, trash path) on a move, the whole plan on a dry run, [] when nothing is left, or None
    when the slot is skipped (the reason is logged). All locks are released before it returns."""
    held = []
    try:
        lock = try_lock(f"{SLOT_PREFIX}{slot}.lock", create=True)
        if lock is None:
            log(f"skip {name}: remote-cargo slot lock {SLOT_PREFIX}{slot}.lock is held")
            return None
        held.append(lock)
        other = try_lock(str(HOME / "Work" / f"mast-slot-{slot}.lock"), create=False)
        if other is None:
            log(f"skip {name}: ~/Work/mast-slot-{slot}.lock is held")
            return None
        if other != "absent":
            held.append(other)
        job = job_running(slot)
        if job:
            log(f"skip {name}: remote-cargo job {job} is running")
            return None
        users = slot_users(slot, target)
        if users:
            log(f"skip {name}: in use by {'; '.join(users[:3])}")
            return None
        now = time.time()
        activity = max([newest_mtime([target / ".rustc_info.json"])]
                       + [profile_activity(p) for p in profiles(target)])
        free = free_kib(root)
        quiet = quiet_minutes(free, args)
        if now - activity < quiet * 60:
            log(f"skip {name}: build output modified {int((now - activity) // 60)} min ago"
                f" (quiet window {quiet:g} min at {gib(free)} free)")
            return None
        plan = plan_slot(target, now, args.stale_profile_hours * 3600)
        if not plan or args.dry_run:
            return plan
        path, profile = plan[0]
        for lock_name in CARGO_LOCKS if profile else ():
            handle = try_lock(str(profile / lock_name), create=False)
            if handle is None:
                log(f"skip {name}: Cargo lock {profile / lock_name} is held")
                return None
            if handle != "absent":
                held.append(handle)
        # Again, now that Cargo's locks are held: a cargo that started during the checks above is
        # waiting on .cargo-lock by now, and must not end up holding a lock in the trash.
        users = slot_users(slot, target)
        if users:
            log(f"skip {name}: in use by {'; '.join(users[:3])}")
            return None
        moved = target / f"{TRASH}{time.strftime('%Y%m%d%H%M%S')}-{path.relative_to(target).as_posix().replace('/', '-')}"
        os.rename(path, moved)
        return path, moved
    finally:
        for handle in held:
            handle.close()


def settle(root):
    """Commit pending frees so statvfs sees them (btrfs frees extents at its next commit)."""
    subprocess.run(["sync", "-f", str(root)], capture_output=True)


def prune_slot(slot, target, size, goal, root, args, log):
    name = f"slot {slot} ({gib(size)})"
    deleted = 0
    while free_kib(root) < goal:
        claimed = claim_next(slot, target, root, args, log, name)
        if claimed is None:
            return
        if not claimed or args.dry_run:
            if not claimed and deleted == 0:
                log(f"skip {name}: no build output to delete")
            for path, _ in claimed:
                log(f"{name}: would delete {path.relative_to(target)}/ ({gib(du_kib(path))})")
            return
        path, moved = claimed
        before = free_kib(root)
        remove(moved)
        settle(root)
        deleted += 1
        log(f"{name}: deleted {path.relative_to(target)}/ ({gib(free_kib(root) - before)} freed)")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--min-free-gib", type=float, default=100)
    parser.add_argument("--target-free-gib", type=float, default=200)
    parser.add_argument("--quiet-minutes", type=float, default=30)
    parser.add_argument("--tight-free-gib", type=float, default=50)
    parser.add_argument("--tight-quiet-minutes", type=float, default=10)
    parser.add_argument("--critical-free-gib", type=float, default=25)
    parser.add_argument("--critical-quiet-minutes", type=float, default=2)
    parser.add_argument("--stale-profile-hours", type=int, default=24)
    parser.add_argument("--slots", default="a b c d e")
    parser.add_argument("--home-min-free-gib", type=float, default=100)
    parser.add_argument("--home-target-free-gib", type=float, default=150)
    parser.add_argument("--home-slots", default="d e", help='"" turns the /home pass off')
    args = parser.parse_args()
    if args.target_free_gib < args.min_free_gib:
        parser.error("--target-free-gib must be at least --min-free-gib")
    if args.home_target_free_gib < args.home_min_free_gib:
        parser.error("--home-target-free-gib must be at least --home-min-free-gib")
    if args.critical_free_gib > args.tight_free_gib:
        parser.error("--critical-free-gib must be at most --tight-free-gib")

    log = Log(log_path(), args.dry_run)
    run_lock = try_lock(RUN_LOCK, create=True)
    if run_lock is None:
        print("another desktop-auto-prune run is active", file=sys.stderr)
        return 0
    try:
        return run(args, log)
    finally:
        log.flush()
        run_lock.close()


def run(args, log):
    status = 0
    volumes = [(ROOT, "MAST_PRUNE_ROOT", args.slots, args.min_free_gib, args.target_free_gib)]
    if args.home_slots.split():
        volumes.append((HOME_ROOT, "MAST_PRUNE_HOME_ROOT", args.home_slots,
                        args.home_min_free_gib, args.home_target_free_gib))
    for root, override, slots, min_gib, target_gib in volumes:
        if not os.environ.get(override) and not os.path.ismount(root):
            log(f"refused: {root} is not mounted")
            status = 1
            continue
        run_volume(root, slots.split(), min_gib, target_gib, args, log)
    return status


def run_volume(root, slot_names, min_gib, target_gib, args, log):
    skips = {}

    def note(message):
        # Every "skip slot <x> ...: reason" also goes into the one-line summary at the end.
        log(message)
        if message.startswith("skip slot "):
            head, _, reason = message.partition(": ")
            skips[head.split()[2]] = reason

    try:
        _run_volume(root, slot_names, min_gib, target_gib, args, note)
    finally:
        if skips:
            log(f"{root}: skipped {len(skips)}: " + "; ".join(f"{slot}: {why}" for slot, why in skips.items()))


def _run_volume(root, slot_names, min_gib, target_gib, args, log):
    before = free_kib(root)
    floor, goal = min_gib * GIB_KIB, target_gib * GIB_KIB
    if before >= floor:
        log(f"{root}: free {gib(before)} >= {min_gib:g}G: nothing to do")
        return
    log(f"{root}: start: free {gib(before)} < {min_gib:g}G, pruning until {target_gib:g}G")

    slots = []
    for slot in slot_names:
        try:
            target, why = resolve_slot(slot, root)
            if target is None:
                log(f"skip slot {slot}: {why}")
                continue
            for leftover in target.glob(TRASH + "*"):
                if args.dry_run:
                    log(f"slot {slot}: would delete leftover {leftover.name}")
                else:
                    remove(leftover)
                    log(f"slot {slot}: deleted leftover {leftover.name}")
            slots.append((du_kib(target), slot, target))
        except OSError as error:
            log(f"slot {slot}: error, skipped: {error}")
    slots.sort(reverse=True)

    for size, slot, target in slots:
        if free_kib(root) >= goal:
            log(f"{root}: goal reached: free {gib(free_kib(root))} >= {target_gib:g}G")
            break
        try:
            prune_slot(slot, target, size, goal, root, args, log)
        except OSError as error:
            log(f"slot {slot}: error, moving on: {error}")

    log(f"{root}: done: free {gib(before)} -> {gib(free_kib(root))}")


if __name__ == "__main__":
    sys.exit(main())
