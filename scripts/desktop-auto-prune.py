#!/usr/bin/env python3
"""Free disk on the desktop build volume by deleting build output from idle slot targets.

Usage: scripts/desktop-auto-prune.py [--dry-run] [--min-free-gib 100] [--target-free-gib 200]

Runs from a systemd --user timer on the desktop every 10 minutes (scripts/systemd/). When the volume
that holds the slot targets (/mnt/rust-builds) has at least --min-free-gib free it does nothing.
Otherwise it walks the slot targets ~/Work/mast-target-<a..f>, biggest first, and stops as soon as
--target-free-gib is free. A slot is skipped, and left untouched, when:
  - its remote-cargo slot lock (/tmp/remote-cargo-slot-<slot>.lock) or ~/Work/mast-slot-<slot>.lock
    is held (non-blocking flock; ui-flow and every remote-cargo start take the former),
  - the job recorded in /tmp/remote-cargo-slot-<slot>.job is still running (remote-cargo releases the
    slot lock once a job has started, so the lock alone does not prove the slot idle),
  - any process except an sccache server has its cwd in the target or the slot checkout
    ~/Work/mast-wt-build-<slot>, or has CARGO_TARGET_DIR pointing into the target,
  - its build output was modified in the last --quiet-minutes, or
  - Cargo's own .cargo-lock/.cargo-build-lock in a profile it would delete is held.
Only build output is deleted: debug/, the incremental/ cache of other profiles, and whole profile
dirs (a dir with .fingerprint/ or .cargo-lock) untouched for --stale-profile-hours. Never source,
worktrees, .git, ui-flow/ui-preview output, or anything outside the mast-target-<slot> dirs. With the
slot lock held, the doomed dirs are renamed to .auto-prune-trash-* inside the same target (instant), the
locks are released, then the trash is deleted, so a start waiting on the slot lock is not held up.
Every run appends to /mnt/rust-builds/desktop-auto-prune.log, rotated to .log.1 at 256 KiB.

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
SLOT_PREFIX = os.environ.get("REMOTE_CARGO_SLOT_PREFIX", "/tmp/remote-cargo-slot-")
JOB_DIR = Path(os.environ.get("MAST_PRUNE_JOB_DIR", "/tmp"))
RUN_LOCK = os.environ.get("MAST_PRUNE_RUN_LOCK", "/tmp/desktop-auto-prune.lock")
LOG = Path(os.environ.get("MAST_PRUNE_LOG", str(ROOT / "desktop-auto-prune.log")))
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
    return newest_mtime([profile] + [profile / sub for sub in
                                     ("deps", ".fingerprint", "build", "incremental", "examples",
                                      ".cargo-lock", ".cargo-build-lock")])


def profiles(target):
    return sorted(child for child in target.iterdir()
                  if child.is_dir() and not child.is_symlink() and not child.name.startswith(TRASH)
                  and any((child / marker).exists() for marker in PROFILE_MARKERS))


def plan_slot(target, now, stale_seconds):
    """The build output dirs to delete in this target, with the profile dirs whose Cargo locks must
    be held while they go."""
    doomed, lock_dirs = [], []
    for profile in profiles(target):
        if profile.name == "debug" or now - profile_activity(profile) > stale_seconds:
            doomed.append(profile)
            lock_dirs.append(profile)
        elif (profile / "incremental").is_dir():
            doomed.append(profile / "incremental")
            lock_dirs.append(profile)
    if not any(p.name == "debug" for p in doomed) and (target / "debug").is_dir():
        # A debug dir without Cargo markers (a half-deleted one) is still build output.
        doomed.append(target / "debug")
    return doomed, lock_dirs


def resolve_slot(slot):
    """The real target dir of a slot, refused unless it is mast-target-<slot> on the ROOT volume."""
    link = HOME / "Work" / f"mast-target-{slot}"
    if not link.exists():
        return None, f"{link} does not exist"
    real = Path(os.path.realpath(link))
    if real.name != f"mast-target-{slot}" or not str(real).startswith(str(ROOT) + "/"):
        return None, f"{link} resolves to {real}, not a mast-target-{slot} under {ROOT}"
    if real.stat().st_dev != ROOT.stat().st_dev:
        return None, f"{real} is not on the {ROOT} volume"
    return real, None


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument("--min-free-gib", type=int, default=100)
    parser.add_argument("--target-free-gib", type=int, default=200)
    parser.add_argument("--quiet-minutes", type=int, default=30)
    parser.add_argument("--stale-profile-hours", type=int, default=24)
    parser.add_argument("--slots", default="a b c d e f")
    args = parser.parse_args()
    if args.target_free_gib < args.min_free_gib:
        parser.error("--target-free-gib must be at least --min-free-gib")

    log = Log(LOG, args.dry_run)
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
    if not os.environ.get("MAST_PRUNE_ROOT") and not os.path.ismount(ROOT):
        log(f"refused: {ROOT} is not mounted")
        return 1
    before = free_kib(ROOT)
    floor, goal = args.min_free_gib * GIB_KIB, args.target_free_gib * GIB_KIB
    if before >= floor:
        log(f"free {gib(before)} >= {args.min_free_gib}G: nothing to do")
        return 0
    log(f"start: free {gib(before)} < {args.min_free_gib}G, pruning until {args.target_free_gib}G")

    slots = []
    for slot in args.slots.split():
        target, why = resolve_slot(slot)
        if target is None:
            log(f"skip slot {slot}: {why}")
            continue
        for leftover in target.glob(TRASH + "*"):
            if args.dry_run:
                log(f"slot {slot}: would delete leftover {leftover}")
            else:
                remove(leftover)
                log(f"slot {slot}: deleted leftover {leftover}")
        slots.append((du_kib(target), slot, target))
    slots.sort(reverse=True)

    now = time.time()
    for size, slot, target in slots:
        if free_kib(ROOT) >= goal:
            break
        name = f"slot {slot} ({gib(size)})"
        held, trash = [], []
        try:
            lock = try_lock(f"{SLOT_PREFIX}{slot}.lock", create=True)
            if lock is None:
                log(f"skip {name}: remote-cargo slot lock {SLOT_PREFIX}{slot}.lock is held")
                continue
            held.append(lock)
            other = try_lock(str(HOME / "Work" / f"mast-slot-{slot}.lock"), create=False)
            if other is None:
                log(f"skip {name}: ~/Work/mast-slot-{slot}.lock is held")
                continue
            if other != "absent":
                held.append(other)
            job = job_running(slot)
            if job:
                log(f"skip {name}: remote-cargo job {job} is running")
                continue
            users = busy_processes([str(target), str(HOME / "Work" / f"mast-target-{slot}")],
                                   [os.path.realpath(HOME / "Work" / f"mast-wt-build-{slot}")])
            if users:
                log(f"skip {name}: in use by {'; '.join(users[:3])}")
                continue
            doomed, lock_dirs = plan_slot(target, now, args.stale_profile_hours * 3600)
            activity = max([newest_mtime([target, target / ".rustc_info.json"])]
                           + [profile_activity(p) for p in profiles(target)])
            if now - activity < args.quiet_minutes * 60:
                log(f"skip {name}: build output modified {int((now - activity) // 60)} min ago")
                continue
            if not doomed:
                log(f"skip {name}: no build output to delete")
                continue
            busy_cargo = None
            for profile in lock_dirs:
                for lock_name in CARGO_LOCKS:
                    handle = try_lock(str(profile / lock_name), create=False)
                    if handle is None:
                        busy_cargo = profile / lock_name
                    elif handle != "absent":
                        held.append(handle)
            if busy_cargo:
                log(f"skip {name}: Cargo lock {busy_cargo} is held")
                continue
            if args.dry_run:
                for path in doomed:
                    log(f"{name}: would delete {path.relative_to(target)}/ ({gib(du_kib(path))})")
                continue
            stamp = time.strftime("%Y%m%d%H%M%S")
            for path in doomed:
                moved = target / f"{TRASH}{stamp}-{path.relative_to(target).as_posix().replace('/', '-')}"
                try:
                    os.rename(path, moved)
                except OSError as error:
                    log(f"{name}: could not move {path} aside: {error}")
                    break
                trash.append((path, moved))
        finally:
            for handle in held:
                handle.close()
        for path, moved in trash:
            freed_from = free_kib(ROOT)
            remove(moved)
            log(f"{name}: deleted {path.relative_to(target)}/ ({gib(free_kib(ROOT) - freed_from)} freed)")

    after = free_kib(ROOT)
    log(f"done: free {gib(before)} -> {gib(after)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
