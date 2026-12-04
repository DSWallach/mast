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
Only build output is deleted: incremental/ caches, whole profile dirs (a dir with .fingerprint/ or
.cargo-lock) untouched for --stale-profile-hours, stale build units, and debug/. Never source,
worktrees, .git, ui-flow/ui-preview output, or anything outside the mast-target-<slot> dirs. A build
unit is one Cargo compile: build/<package>/<hash>/ in Cargo's build-dir layout, or the <name>-<hash>
entries in deps/, build/, .fingerprint/ and examples/ in the older one. The sweep (cargo-sweep
style) takes, per package and target (lib, test-lib, each integration test, example, bin, build
script run: the <name>.json files in the unit's fingerprint), every unit beyond the --sweep-keep (4)
newest that was not used since the job started (job end) or the quiet window began (timer), and any
unit unused for --sweep-days (3).
Use is the newest mtime of the unit and its direct children and the mtime and atime of its
fingerprint files (relatime: a day precise). One step at a time (incremental caches first, then
stale profiles, then the sweep of a profile, then debug/), with the locks held and the checks
passed, the output is renamed into .auto-prune-trash-* inside the same target (instant; a sweep
restores the times of the dirs its units left, so it does not read as build activity), the locks
are released, then the trash is deleted, so a start waiting on the slot lock (10 s) is not held up.
The prune log line for each step gives the GiB it freed. Sizes for --dry-run are measured after the locks are released. An OSError in one slot is
logged and the run moves on to the next slot.
After each delete the filesystem is synced (sync -f) before free space is measured again, because
btrfs (/home) only returns freed extents at its next commit.
Every run appends to /mnt/rust-builds/desktop-auto-prune.log, rotated to .log.1 at 256 KiB; when
/mnt/rust-builds is not mounted it logs to ~/.local/state/mast/desktop-auto-prune.log instead (never
into the bare mount point), refuses the /mnt pass, still runs the /home pass, and exits 1. The unit
therefore does not require the /mnt mount.

Single-slot passes, for remote-cargo.sh (no run lock, so they never wait on or block the timer):
  --slot <s> --job-end <name> [--dir-lock <file>]: right after job <name>'s exit marker. When the
    slot's volume is under its trigger, delete the slot's incremental caches, stale profiles and the
    build units the sweep takes toward the volume's goal, and debug/ only below --critical-free-gib.
    It takes the slot lock and then remote-cargo's checkout dir lock itself without waiting, skips a
    slot that moved on to another job, and does not count output written before the job's exit
    marker as recent.
  --slot <s> --admit --goal-kib <n> --floor-kib <n>: while a start holds the slot and dir locks (it
    found the slot idle under them), so no slot lock and no quiet window. Delete incremental caches,
    stale profiles and swept units until <goal> KiB are free, and debug/ only while less than <floor>
    KiB are free.
  Every other check above still applies. These passes log to the same file, tagged, and only when
  they act.
A slot whose target resolves to the other volume (d and e in the /mnt pass) is logged as "not on
this filesystem", not as a skip.

sccache: every timer run and every job-end pass trims the sccache dir all slots' servers share
(--sccache-dir; SCCACHE_DIR, dir in ~/.config/sccache/config, or ~/.cache/sccache) to --sccache-cap
(SCCACHE_CACHE_SIZE, else 20G), oldest mtime first, whatever the free space; see trim_sccache.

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
import re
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
CARGO_LOCKS = (".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock")
UNIT_HASH = re.compile(r"-([0-9a-f]{16})(?:\.[A-Za-z0-9_.]+)?$")
HEX16 = re.compile(r"[0-9a-f]{16}")
SCCACHE_QUIET_SECONDS = 600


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
        if not self.lines:
            return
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


def du_kib(*paths):
    run = subprocess.run(["du", "-skc", "--", *map(str, paths)], capture_output=True, text=True)
    try:
        return int(run.stdout.splitlines()[-1].split()[0])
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


def unit_activity(paths):
    """Newest sign of use of one build unit: the mtime of its entries and of their direct children,
    and the mtime and atime of its fingerprint files (Cargo reads those on every build that uses the
    unit; under relatime the atime is at worst a day old). Directory atimes are left out: du and the
    timer's own scans set them."""
    newest = 0.0
    for path in paths:
        try:
            newest = max(newest, path.lstat().st_mtime)
            if not path.is_dir() or path.is_symlink():
                continue
            fingerprint = path if path.parent.name == ".fingerprint" else path / "fingerprint"
            for child in os.scandir(path):
                newest = max(newest, child.stat(follow_symlinks=False).st_mtime)
            if fingerprint.is_dir():
                for child in os.scandir(fingerprint):
                    info = child.stat(follow_symlinks=False)
                    newest = max(newest, info.st_mtime, info.st_atime if child.is_file() else 0)
        except FileNotFoundError:
            pass
    return newest


def unit_targets(paths):
    """Which Cargo target(s) a unit builds, from its fingerprint file names: lib-mast_ui,
    test-lib-mast_ui, test-integration-test-engine, example-doc_inspect,
    run-build-script-build-script-build and the like (each has a <name>.json). Units of one package
    with different targets are different builds, not old copies of each other."""
    names = set()
    for path in paths:
        fingerprint = path if path.parent.name == ".fingerprint" else path / "fingerprint"
        try:
            names.update(entry.name[:-5] for entry in os.scandir(fingerprint)
                         if entry.name.endswith(".json"))
        except (FileNotFoundError, NotADirectoryError):
            pass
    return " ".join(sorted(names))


def build_units(profile):
    """The build units of one profile, {key: (package, [paths])}. Cargo's build-dir layout (1.100)
    keeps each unit in build/<package>/<16-hex hash>/; the older layout spreads one over deps/,
    build/, .fingerprint/ and examples/ entries named <name>-<hash>, grouped here by hash."""
    units = {}
    for sub in ("build", ".fingerprint", "deps", "examples"):
        try:
            entries = list(os.scandir(profile / sub))
        except (FileNotFoundError, NotADirectoryError):
            continue
        for entry in entries:
            if entry.name.startswith("."):
                continue
            match = UNIT_HASH.search(entry.name)
            if match:
                key, name = match.group(1), entry.name[:match.start()]
                package, paths = units.get(key, (None, []))
                paths.append(Path(entry.path))
                if sub == ".fingerprint" or package is None:
                    package = name if sub == ".fingerprint" else name.removeprefix("lib")
                units[key] = (package, paths)
            elif sub == "build" and entry.is_dir(follow_symlinks=False):
                for unit in os.scandir(entry.path):
                    if HEX16.fullmatch(unit.name) and unit.is_dir(follow_symlinks=False):
                        units[f"{entry.name}/{unit.name}"] = (entry.name, [Path(unit.path)])
    return units


def sweep_plan(profile, now, since, args):
    """The build units in a profile to sweep, cargo-sweep style: a unit goes when it has not been
    used for --sweep-days, or when there are more than --sweep-keep newer units of the same package
    and target (lib, test-lib, each integration test, example, bin, build script run; see
    unit_targets) and it was not used since `since` (the finished job's start at job end; the quiet
    window's start otherwise). Old hashes from earlier commits and feature sets pile up there (206
    builds of one crate in a day on the desktop); a swept unit that is needed again is rebuilt."""
    by_package = {}
    for package, paths in build_units(profile).values():
        key = (package, unit_targets(paths))
        by_package.setdefault(key, []).append((unit_activity(paths), paths))
    doomed = []
    for units in by_package.values():
        units.sort(key=lambda unit: unit[0], reverse=True)
        for rank, (activity, paths) in enumerate(units):
            if now - activity > args.sweep_days * 86400 or (rank >= args.sweep_keep and activity < since):
                doomed.extend(paths)
    return doomed


def plan_slot(target, now, stale_seconds, since=None, args=None):
    """The build output to delete in this target, cheapest to lose first: (path, profile dir whose
    Cargo locks must be held while it goes, kind, swept units), kind being incremental, stale, sweep
    or debug. A sweep item (only with `since` and `args`) carries the profile's stale build units."""
    incremental, stale, sweep, debug = [], [], [], []
    for profile in profiles(target):
        if profile.name != "debug" and now - profile_activity(profile) > stale_seconds:
            stale.append((profile, profile, "stale", None))
            continue
        if (profile / "incremental").is_dir():
            incremental.append((profile / "incremental", profile, "incremental", None))
        if args is not None:
            units = sweep_plan(profile, now, since, args)
            if units:
                sweep.append((profile, profile, "sweep", units))
        if profile.name == "debug":
            debug.append((profile, profile, "debug", None))
    if not debug and (target / "debug").is_dir():
        # A debug dir without Cargo markers (a half-deleted one) is still build output.
        debug.append((target / "debug", None, "debug", None))
    return incremental + stale + sweep + debug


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


class Mode:
    """How a pass treats one slot. The timer pass (the default) takes the slot lock itself, waits
    out the quiet window and may delete any build output. A job-end pass (remote-cargo's runner,
    right after its job's exit marker) also takes the slot lock and the checkout dir lock itself,
    does not count output its own finished job wrote as recent, sweeps units that job did not use,
    and deletes debug/ only below the critical level. An admission pass runs while remote-cargo's
    start holds the slot lock and the checkout dir lock (it measured the slot idle under them), so
    it takes neither and does not wait out the quiet window; it deletes debug/ only while the volume
    is below the admission floor."""

    def __init__(self, held=False, job=None, kinds=("incremental", "stale", "sweep", "debug"),
                 floor_kib=None, dir_lock=None):
        self.held, self.job, self.kinds, self.floor_kib = held, job, kinds, floor_kib
        self.dir_lock = dir_lock

    def allows(self, kind, free):
        if kind == "debug" and self.floor_kib is not None:
            return free < self.floor_kib
        return kind in self.kinds


TIMER = Mode()


def job_start(job):
    """When remote-cargo's runner for job started: it writes <job>.pid first thing."""
    try:
        return (JOB_DIR / f"{job}.pid").stat().st_mtime
    except FileNotFoundError:
        return None


def job_end_activity_ok(job, activity):
    """True when the slot's newest output is no newer than its finished job's exit marker (with a
    few seconds of slack for the runner's own writes), so the output is that job's."""
    try:
        finished = (JOB_DIR / f"{job}.exit").stat().st_mtime
    except FileNotFoundError:
        return False
    return activity <= finished + 5


def claim_next(slot, target, root, args, log, name, mode=TIMER):
    """With every check passed and the locks held, move the next doomed dir aside. Returns
    (original, trash path) on a move, the whole plan on a dry run, [] when nothing is left, or None
    when the slot is skipped (the reason is logged). All locks it took are released before it
    returns; a held mode's caller keeps its own."""
    held = []
    try:
        if not mode.held:
            lock = try_lock(f"{SLOT_PREFIX}{slot}.lock", create=True)
            if lock is None:
                log(f"skip {name}: remote-cargo slot lock {SLOT_PREFIX}{slot}.lock is held")
                return None
            held.append(lock)
        if mode.dir_lock:
            dir_lock = try_lock(mode.dir_lock, create=True)
            if dir_lock is None:
                log(f"skip {name}: the checkout dir lock {mode.dir_lock} is held")
                return None
            held.append(dir_lock)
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
        if mode.job:
            try:
                recorded = Path(f"{SLOT_PREFIX}{slot}.job").read_text().strip()
            except FileNotFoundError:
                recorded = ""
            if recorded != mode.job:
                log(f"skip {name}: the slot moved on from job {mode.job} to {recorded or 'none'}")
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
        recent = now - activity < quiet * 60
        if recent and mode.job and job_end_activity_ok(mode.job, activity):
            recent = False
        if recent and not mode.held:
            log(f"skip {name}: build output modified {int((now - activity) // 60)} min ago"
                f" (quiet window {quiet:g} min at {gib(free)} free)")
            return None
        if mode.held:
            since = now
        elif mode.job:
            since = job_start(mode.job) or now - quiet * 60
        else:
            since = now - quiet * 60
        plan = [(path, profile, units) for path, profile, kind, units
                in plan_slot(target, now, args.stale_profile_hours * 3600, since, args)
                if mode.allows(kind, free)]
        if not plan or args.dry_run:
            return plan
        path, profile, units = plan[0]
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
        if units is None:
            os.rename(path, moved)
            return path, moved, None
        # A sweep: each unit moves into one trash dir, under the same relative path. The dirs they
        # leave keep their times, so the sweep does not read as build activity (the quiet window).
        moved = moved.with_name(moved.name + "-sweep")
        swept, parents = 0, {}
        for unit in units:
            if unit.parent not in parents:
                info = unit.parent.stat()
                parents[unit.parent] = (info.st_atime_ns, info.st_mtime_ns)
            dest = moved / unit.relative_to(path)
            dest.parent.mkdir(parents=True, exist_ok=True)
            try:
                os.rename(unit, dest)
                swept += 1
            except FileNotFoundError:
                pass
        for parent, times in parents.items():
            os.utime(parent, ns=times)
        return path, moved, swept
    finally:
        for handle in held:
            handle.close()


def settle(root):
    """Commit pending frees so statvfs sees them (btrfs frees extents at its next commit)."""
    subprocess.run(["sync", "-f", str(root)], capture_output=True)


def prune_slot(slot, target, size, goal, root, args, log, mode=TIMER):
    name = f"slot {slot} ({gib(size)})" if size is not None else f"slot {slot}"
    deleted = 0
    while free_kib(root) < goal:
        claimed = claim_next(slot, target, root, args, log, name, mode)
        if claimed is None:
            return deleted
        if not claimed or args.dry_run:
            if not claimed and deleted == 0:
                log(f"skip {name}: no build output to delete")
            for path, _, units in claimed:
                if units is None:
                    log(f"{name}: would delete {path.relative_to(target)}/ ({gib(du_kib(path))})")
                else:
                    log(f"{name}: would sweep {len(units)} stale build unit entries from"
                        f" {path.relative_to(target)}/ ({gib(du_kib(*units))})")
            return deleted
        path, moved, swept = claimed
        before = free_kib(root)
        remove(moved)
        settle(root)
        deleted += 1
        freed = gib(free_kib(root) - before)
        if swept is None:
            log(f"{name}: deleted {path.relative_to(target)}/ ({freed} freed)")
        else:
            log(f"{name}: swept {swept} stale build unit entries from {path.relative_to(target)}/ ({freed} freed)")
    return deleted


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
    parser.add_argument("--sweep-days", type=float, default=3,
                        help="sweep build units not used for this many days")
    parser.add_argument("--sweep-keep", type=int, default=4,
                        help="per package and target, keep this many newest build units (and any"
                             " used since the job or quiet window started)")
    parser.add_argument("--sccache-dir", help="the shared sccache dir (default: SCCACHE_DIR, then"
                        " dir in ~/.config/sccache/config, then ~/.cache/sccache)")
    parser.add_argument("--sccache-cap", default=os.environ.get("SCCACHE_CACHE_SIZE") or "20G",
                        help="trim the shared sccache dir to this size (sccache's size syntax)")
    parser.add_argument("--slots", default="a b c d e")
    parser.add_argument("--home-min-free-gib", type=float, default=100)
    parser.add_argument("--home-target-free-gib", type=float, default=150)
    parser.add_argument("--home-slots", default="d e", help='"" turns the /home pass off')
    parser.add_argument("--slot", help="prune only this slot (with --job-end or --admit)")
    parser.add_argument("--job-end", metavar="NAME",
                        help="remote-cargo job NAME just finished in --slot: prune its incremental"
                             " caches and stale profiles when the slot's volume is under its trigger")
    parser.add_argument("--admit", action="store_true",
                        help="remote-cargo's start holds the --slot lock: prune toward --goal-kib")
    parser.add_argument("--goal-kib", type=int, help="--admit: stop once this much is free")
    parser.add_argument("--floor-kib", type=int,
                        help="--admit: delete debug/ too while less than this is free")
    parser.add_argument("--dir-lock", help="--job-end: the slot checkout's remote-cargo dir lock,"
                        " held (non-blocking) with the slot lock while output moves aside")
    args = parser.parse_args()
    if bool(args.slot) != bool(args.job_end or args.admit) or (args.job_end and args.admit):
        parser.error("--slot needs exactly one of --job-end and --admit")
    if args.dir_lock and not args.job_end:
        parser.error("--dir-lock goes with --job-end")
    try:
        args.sccache_cap_bytes = size_bytes(args.sccache_cap)
    except ValueError:
        parser.error(f"--sccache-cap: not a size: {args.sccache_cap}")
    if args.admit and (args.goal_kib is None or args.floor_kib is None):
        parser.error("--admit needs --goal-kib and --floor-kib")
    if args.target_free_gib < args.min_free_gib:
        parser.error("--target-free-gib must be at least --min-free-gib")
    if args.home_target_free_gib < args.home_min_free_gib:
        parser.error("--home-target-free-gib must be at least --home-min-free-gib")
    if args.critical_free_gib > args.tight_free_gib:
        parser.error("--critical-free-gib must be at most --tight-free-gib")

    log = Log(log_path(), args.dry_run)
    if args.slot:
        log.tag += f" [job-end {args.job_end}]" if args.job_end else " [admit]"
        try:
            return run_slot(args, log)
        finally:
            log.flush()
    run_lock = try_lock(RUN_LOCK, create=True)
    if run_lock is None:
        print("another desktop-auto-prune run is active", file=sys.stderr)
        return 0
    try:
        status = run(args, log)
        trim_sccache(args, log)
        return status
    finally:
        log.flush()
        run_lock.close()


def run_slot(args, log):
    """One slot, for remote-cargo (no run lock, so it never waits on or blocks the timer; the slot
    lock and Cargo's locks keep the two apart). Logs only when it deletes or skips."""
    volumes = [(ROOT, args.min_free_gib, args.target_free_gib),
               (HOME_ROOT, args.home_min_free_gib, args.home_target_free_gib)]
    for root, min_gib, target_gib in volumes:
        try:
            target, _ = resolve_slot(args.slot, root)
        except OSError:
            target = None
        if target is not None:
            break
    else:
        log(f"skip slot {args.slot}: its target is not a mast-target-{args.slot} on {ROOT} or {HOME_ROOT}")
        return 0
    kinds = ("incremental", "stale", "sweep")
    if args.job_end:
        trim_sccache(args, log)
        mode = Mode(job=args.job_end, kinds=kinds, floor_kib=args.critical_free_gib * GIB_KIB,
                    dir_lock=args.dir_lock)
        floor, goal = min_gib * GIB_KIB, target_gib * GIB_KIB
        if free_kib(root) >= floor:
            return 0
    else:
        mode = Mode(held=True, kinds=kinds, floor_kib=args.floor_kib)
        goal = args.goal_kib
    before = free_kib(root)
    try:
        prune_slot(args.slot, target, None, goal, root, args, log, mode)
    except OSError as error:
        log(f"slot {args.slot}: error: {error}")
    log(f"slot {args.slot} on {root}: free {gib(before)} -> {gib(free_kib(root))}")
    return 0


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


def size_bytes(text):
    """sccache's size syntax: a number with an optional K, M, G or T suffix (powers of 1024)."""
    text = text.strip().upper()
    scale = {"K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40}.get(text[-1:], 1)
    number = text[:-1] if scale != 1 else text
    return int(float(number) * scale)


def sccache_dir(args):
    if args.sccache_dir:
        return Path(args.sccache_dir)
    if os.environ.get("SCCACHE_DIR"):
        return Path(os.environ["SCCACHE_DIR"])
    try:
        config = (HOME / ".config" / "sccache" / "config").read_text()
        match = re.search(r'^\s*dir\s*=\s*"([^"]+)"', config, re.M)
        if match:
            return Path(match.group(1))
    except OSError:
        pass
    return HOME / ".cache" / "sccache"


def trim_sccache(args, log):
    """Trim the one sccache dir the per-slot servers (ports 4227-4231) share down to the cap,
    oldest first. Each server counts only its own writes against SCCACHE_CACHE_SIZE, so five of them
    on one dir would not hold it to one cap between restarts. sccache stamps an entry's mtime on
    every hit, so the oldest mtime is the least recently used. Entries written in the last 10
    minutes stay (a write may be in flight). A server ignores an entry already gone when it evicts,
    and a hit on one is a cache read error: that compile runs without the cache. One trim at a time
    (a lock file in the dir); a busy lock skips this one."""
    if args.dry_run:
        return
    cache = sccache_dir(args)
    if not cache.is_dir():
        return
    lock = try_lock(str(cache / ".mast-trim.lock"), create=True)
    if lock is None:
        return
    try:
        entries, total = [], 0
        cutoff = time.time() - SCCACHE_QUIET_SECONDS
        for dirpath, _, files in os.walk(cache):
            for file in files:
                path = os.path.join(dirpath, file)
                try:
                    info = os.lstat(path)
                except FileNotFoundError:
                    continue
                total += info.st_blocks * 512
                if file != ".mast-trim.lock" and info.st_mtime < cutoff:
                    entries.append((info.st_mtime, info.st_blocks * 512, path))
        if total <= args.sccache_cap_bytes:
            return
        before, deleted = total, 0
        entries.sort()
        for _, size, path in entries:
            if total <= args.sccache_cap_bytes:
                break
            try:
                os.unlink(path)
            except FileNotFoundError:
                pass
            total -= size
            deleted += 1
        log(f"sccache {cache}: {gib(before // 1024)} over the {args.sccache_cap} cap:"
            f" deleted the {deleted} oldest entries, now {gib(total // 1024)}")
    except OSError as error:
        log(f"sccache {cache}: error: {error}")
    finally:
        lock.close()


def other_volume(slot, root):
    """The other prune volume a slot's target resolves to, or None."""
    for other in (ROOT, HOME_ROOT):
        if other == root:
            continue
        try:
            if resolve_slot(slot, other)[0] is not None:
                return other
        except OSError:
            pass
    return None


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
                elsewhere = other_volume(slot, root)
                if elsewhere:
                    # Not a skip: the pass for that volume handles it (d and e live on /home).
                    log(f"slot {slot}: not on this filesystem ({elsewhere}, not {root})")
                else:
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
