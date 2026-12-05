#!/usr/bin/env python3
"""Verify desktop-auto-prune deletes only idle slots' build output and skips busy slots."""
import fcntl
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

root = Path(__file__).resolve().parents[2]
script = root / "scripts/desktop-auto-prune.py"
OLD = time.time() - 3 * 86400


def touch(path, mtime=OLD):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("x" * 4096)
    os.utime(path, (mtime, mtime))


def age(path, mtime=OLD):
    for dirpath, dirs, files in os.walk(path, topdown=False):
        for name in files + dirs:
            os.utime(os.path.join(dirpath, name), (mtime, mtime), follow_symlinks=False)
    os.utime(path, (mtime, mtime))


def make_target(target):
    for profile in ("debug", "installed"):
        touch(target / profile / ".cargo-lock")
        touch(target / profile / ".fingerprint/x/f")
        touch(target / profile / "deps/libx-0123456789abcdef.rlib")
        touch(target / profile / "incremental/x/y")
    touch(target / "ui-flow/run/shot.png")
    touch(target / "tmp/keep")
    age(target)


with tempfile.TemporaryDirectory(prefix="mast-auto-prune-test-") as directory:
    base = Path(directory)
    home, volume, tmp = base / "home", base / "volume", base / "tmp"
    for path in (home / "Work", volume, tmp):
        path.mkdir(parents=True)
    targets = {}
    elsewhere = base / "elsewhere"
    for slot in "abcdefghijkl":
        # j points outside the volume, k at a dir with the wrong name.
        target = {"j": elsewhere / "mast-target-j", "k": volume / "mast-target-x"}.get(
            slot, volume / f"mast-target-{slot}")
        make_target(target)
        (home / "Work" / f"mast-target-{slot}").symlink_to(target)
        (home / "Work" / f"mast-wt-build-{slot}" / "src").mkdir(parents=True)
        targets[slot] = target
    # c: recent output; f: a held Cargo lock; g: an installed profile still in use.
    touch(targets["c"] / "debug/deps/libnew-0123456789abcdef.rlib", time.time())
    now = time.time()
    os.utime(targets["g"] / "installed/deps", (now - 7200, now - 7200))
    os.utime(targets["g"] / "installed", (now - 7200, now - 7200))
    leftover = targets["a"] / ".auto-prune-trash-20261201000000-debug"
    touch(leftover / "deps/old")
    env = dict(os.environ, MAST_PRUNE_HOME=str(home), MAST_PRUNE_ROOT=str(volume),
               REMOTE_CARGO_SLOT_PREFIX=f"{tmp}/remote-cargo-slot-", MAST_PRUNE_JOB_DIR=str(tmp),
               MAST_PRUNE_RUN_LOCK=f"{tmp}/run.lock", MAST_PRUNE_LOG=f"{volume}/prune.log")

    def run(*extra):
        out = subprocess.run([sys.executable, "-I", str(script), "--slots", "a b c d e f g h i j k l",
                              "--home-slots", "", *extra], env=env, capture_output=True, text=True)
        assert out.returncode == 0, out.stderr + out.stdout
        return out.stdout

    # Plenty of space: nothing happens.
    assert "nothing to do" in run("--min-free-gib", "0", "--target-free-gib", "0")

    slot_b = open(f"{tmp}/remote-cargo-slot-b.lock", "a")
    fcntl.flock(slot_b, fcntl.LOCK_EX)
    job = subprocess.Popen(["sleep", "60"])
    (tmp / "remote-cargo-slot-d.job").write_text("job-d\n")
    (tmp / "job-d.pid").write_text(f"{job.pid}\n")
    user = subprocess.Popen(["sleep", "60"], cwd=home / "Work" / "mast-wt-build-e")
    cargo_f = open(targets["f"] / "debug/.cargo-lock", "a")
    fcntl.flock(cargo_f, fcntl.LOCK_EX)
    slot_h = open(home / "Work/mast-slot-h.lock", "a")
    fcntl.flock(slot_h, fcntl.LOCK_EX)
    user_i = subprocess.Popen(["sleep", "60"], cwd=tmp,
                              env=dict(os.environ, CARGO_TARGET_DIR=str(home / "Work/mast-target-i")))
    # l: its recorded job's pid is alive but was reused (start time differs), so the slot is idle.
    reused = subprocess.Popen(["sleep", "60"])
    (tmp / "remote-cargo-slot-l.job").write_text("job-l\n")
    (tmp / "job-l.pid").write_text(f"{reused.pid}\n")
    (tmp / "job-l.start").write_text("1\n")
    huge = ("--min-free-gib", "1000000", "--target-free-gib", "1000000")
    try:
        out = run("--dry-run", *huge)
        assert "slot a" in out and "would delete debug/" in out, out
        assert all((targets[s] / "debug").is_dir() for s in "abcdefghijkl"), "dry run deleted"
        assert leftover.is_dir() and "would delete leftover" in out, out

        out = run(*huge)
        assert "skip slot b" in out and "slot lock" in out, out
        assert "skip slot c" in out and "modified 0 min ago" in out, out
        assert "skip slot d" in out and "job job-d is running" in out, out
        assert "skip slot e" in out and f"pid {user.pid}" in out, out
        assert "skip slot f" in out and "Cargo lock" in out, out
        assert "skip slot h" in out and "mast-slot-h.lock is held" in out, out
        assert "skip slot i" in out and f"pid {user_i.pid}" in out and "CARGO_TARGET_DIR" in out, out
        assert "skip slot j" in out and "not a mast-target-j under" in out, out
        assert "skip slot k" in out and "not a mast-target-k under" in out, out
        assert not leftover.exists() and "deleted leftover" in out, out
        assert not (targets["l"] / "debug").exists(), "a reused pid kept slot l busy"
        # f: only debug/ is locked by Cargo; its stale installed/ profile may still go.
        assert (targets["f"] / "debug/deps").is_dir(), "slot f debug was touched"
        for slot in "bcdehijk":
            assert (targets[slot] / "debug/deps").is_dir(), f"slot {slot} was touched"
            assert (targets[slot] / "installed/incremental").is_dir(), f"slot {slot} was touched"
        a, g = targets["a"], targets["g"]
        assert not (a / "debug").exists() and not (a / "installed").exists(), out
        assert (a / "ui-flow/run/shot.png").exists() and (a / "tmp/keep").exists()
        assert not (g / "debug").exists() and not (g / "installed/incremental").exists(), out
        assert (g / "installed/deps").is_dir(), "a recent profile lost more than incremental/"
        assert not list(a.glob(".auto-prune-trash-*")), "trash left behind"
        assert (home / "Work/mast-wt-build-a/src").is_dir()
        log = (volume / "prune.log").read_text()
        assert "start: free" in log and "done: free" in log and "skip slot b" in log, log

        # A job that finished no longer blocks its slot.
        (tmp / "job-d.exit").write_text("exit 0\n")
        assert "slot d" in run(*huge) and not (targets["d"] / "debug").exists()
    finally:
        job.kill()
        user.kill()
        user_i.kill()
        reused.kill()
        slot_h.close()
        slot_b.close()
        cargo_f.close()

# The goal is checked after every directory: once it is met nothing more goes.
with tempfile.TemporaryDirectory(prefix="mast-auto-prune-goal-") as directory:
    base = Path(directory)
    home, volume, tmp = base / "home", base / "volume", base / "tmp"
    for path in (home / "Work", volume, tmp):
        path.mkdir(parents=True)
    for slot in "mn":
        make_target(volume / f"mast-target-{slot}")
        (home / "Work" / f"mast-target-{slot}").symlink_to(volume / f"mast-target-{slot}")
    os.environ.update(MAST_PRUNE_HOME=str(home), MAST_PRUNE_ROOT=str(volume),
                      REMOTE_CARGO_SLOT_PREFIX=f"{tmp}/remote-cargo-slot-", MAST_PRUNE_JOB_DIR=str(tmp),
                      MAST_PRUNE_RUN_LOCK=f"{tmp}/run.lock", MAST_PRUNE_LOG=f"{volume}/prune.log")
    spec = importlib.util.spec_from_file_location("desktop_auto_prune", script)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    state = {"free": 0, "removed": []}
    real_remove = module.remove

    def fake_remove(path):
        real_remove(path)
        state["removed"].append(path.name)
        state["free"] = 300 * module.GIB_KIB

    module.free_kib = lambda path: state["free"]
    module.remove = fake_remove
    sys.argv = ["desktop-auto-prune", "--slots", "m n", "--home-slots", ""]
    assert module.main() == 0
    assert len(state["removed"]) == 1, state
    # The cheapest output goes first: debug/incremental/, before any whole profile.
    assert state["removed"][0].endswith("-debug-incremental"), state
    remaining = sum((volume / f"mast-target-{s}" / d).is_dir() for s in "mn" for d in ("debug", "installed"))
    assert remaining == 4, remaining
    assert "goal reached" in (volume / "prune.log").read_text()

# D-73: overflow slots d and e keep plain targets on /home, pruned under the /home thresholds, while
# slot a stays on the build volume; each pass prunes only the targets on its own volume.
with tempfile.TemporaryDirectory(prefix="mast-auto-prune-home-") as directory:
    base = Path(directory)
    home, volume, tmp = base / "home", base / "volume", base / "tmp"
    for path in (home / "Work", volume, tmp):
        path.mkdir(parents=True)
    make_target(volume / "mast-target-a")
    (home / "Work" / "mast-target-a").symlink_to(volume / "mast-target-a")
    for slot in "de":
        make_target(home / "Work" / f"mast-target-{slot}")
    busy_e = open(tmp / "remote-cargo-slot-e.lock", "a")
    fcntl.flock(busy_e, fcntl.LOCK_EX)
    env = dict(os.environ, MAST_PRUNE_HOME=str(home), MAST_PRUNE_ROOT=str(volume),
               MAST_PRUNE_HOME_ROOT=str(home), REMOTE_CARGO_SLOT_PREFIX=f"{tmp}/remote-cargo-slot-",
               MAST_PRUNE_JOB_DIR=str(tmp), MAST_PRUNE_RUN_LOCK=f"{tmp}/run.lock",
               MAST_PRUNE_LOG=f"{volume}/prune.log")

    def run_home(*extra):
        out = subprocess.run([sys.executable, "-I", str(script), *extra], env=env,
                             capture_output=True, text=True)
        assert out.returncode == 0, out.stderr + out.stdout
        return out.stdout

    try:
        # The build volume is fine and /home is fine: nothing moves.
        out = run_home("--min-free-gib", "0", "--target-free-gib", "0",
                       "--home-min-free-gib", "0", "--home-target-free-gib", "0")
        assert out.count("nothing to do") == 2, out
        # Only /home is short: d goes, e (slot lock held) and a (other volume) stay.
        out = run_home("--min-free-gib", "0", "--target-free-gib", "0",
                       "--home-min-free-gib", "1000000", "--home-target-free-gib", "1000000")
        assert f"{home}: start: free" in out, out
        assert "skip slot e" in out and "slot lock" in out, out
        assert not (home / "Work/mast-target-d/debug").exists(), out
        assert (home / "Work/mast-target-d/ui-flow/run/shot.png").exists()
        assert (home / "Work/mast-target-e/debug/deps").is_dir(), "busy slot e was touched"
        assert (volume / "mast-target-a/debug/deps").is_dir(), "the /home pass touched slot a"
        # Only the build volume is short: d and e on /home are skipped there, a is pruned.
        out = run_home("--min-free-gib", "1000000", "--target-free-gib", "1000000",
                       "--home-min-free-gib", "0", "--home-target-free-gib", "0")
        # They are reported as belonging to the /home pass, not as skips (the 05:50 "skipped 5"
        # on 2026-12-04 counted d and e although they were never this pass's to prune).
        assert f"slot d: not on this filesystem ({home}, not {volume})" in out and "skip slot d" not in out, out
        assert f"slot e: not on this filesystem ({home}, not {volume})" in out and "skip slot e" not in out, out
        summary = [line for line in out.splitlines() if f"{volume}: skipped" in line]
        assert summary and all(" d: " not in l and " e: " not in l for l in summary), out
        assert not (volume / "mast-target-a/debug").exists(), out
        assert (home / "Work/mast-target-e/debug/deps").is_dir()
        # Without the build volume (here: the default /mnt/rust-builds, when it is not mounted) the
        # /home pass still runs, and the log goes under ~/.local/state, not into the mount point.
        if not os.path.ismount("/mnt/rust-builds"):
            bare = {k: v for k, v in env.items() if k not in ("MAST_PRUNE_ROOT", "MAST_PRUNE_LOG")}
            out = subprocess.run([sys.executable, "-I", str(script), "--home-min-free-gib", "1000000",
                                  "--home-target-free-gib", "1000000"], env=bare,
                                 capture_output=True, text=True)
            assert out.returncode == 1, out.stderr + out.stdout
            assert "refused: /mnt/rust-builds is not mounted" in out.stdout, out.stdout
            assert f"{home}: start: free" in out.stdout and "skip slot e" in out.stdout, out.stdout
            fallback = home / ".local/state/mast/desktop-auto-prune.log"
            assert "not mounted" in fallback.read_text(), "no fallback log"
    finally:
        busy_e.close()


# The quiet window shrinks as the volume fills: 30 min with >= 50G free, 10 min below 50G, and a
# 2 min floor below 25G (only the hard checks remain), measured before each delete. Each pass ends
# with a one-line summary of every slot it skipped and why.
with tempfile.TemporaryDirectory(prefix="mast-auto-prune-quiet-") as directory:
    base = Path(directory)
    home, volume, tmp = base / "home", base / "volume", base / "tmp"
    for path in (home / "Work", volume, tmp):
        path.mkdir(parents=True)
    ages = {"p": 15, "q": 5, "r": 1}  # minutes since the slot's last build output
    for slot, minutes in ages.items():
        target = volume / f"mast-target-{slot}"
        make_target(target)
        age(target, time.time() - minutes * 60)
        (home / "Work" / f"mast-target-{slot}").symlink_to(target)
    os.environ.update(MAST_PRUNE_HOME=str(home), MAST_PRUNE_ROOT=str(volume),
                      REMOTE_CARGO_SLOT_PREFIX=f"{tmp}/remote-cargo-slot-", MAST_PRUNE_JOB_DIR=str(tmp),
                      MAST_PRUNE_RUN_LOCK=f"{tmp}/run.lock", MAST_PRUNE_LOG=f"{volume}/prune.log")
    spec = importlib.util.spec_from_file_location("desktop_auto_prune_quiet", script)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    free = {"gib": 0}
    module.free_kib = lambda path: free["gib"] * module.GIB_KIB
    module.settle = lambda root: None

    class Args:
        quiet_minutes, tight_free_gib, tight_quiet_minutes = 30, 50, 10
        critical_free_gib, critical_quiet_minutes = 25, 2
    for gib_free, want in ((300, 30), (50, 30), (49.9, 10), (25, 10), (24.9, 2), (0, 2)):
        assert module.quiet_minutes(gib_free * module.GIB_KIB, Args) == want, (gib_free, want)

    def pruned(slot):
        return not (volume / f"mast-target-{slot}" / "debug").exists()

    def prune_at(gib_free):
        free["gib"] = gib_free
        log_file = volume / "prune.log"
        log_file.unlink(missing_ok=True)
        sys.argv = ["desktop-auto-prune", "--slots", "p q r", "--home-slots", "",
                    "--min-free-gib", "1000", "--target-free-gib", "1000"]
        assert module.main() == 0
        return log_file.read_text()

    # 60G free: the full 30 min window; every slot is too recent.
    out = prune_at(60)
    assert not any(pruned(s) for s in "pqr"), out
    assert "quiet window 30 min at 60.0G free" in out, out
    summary = [line for line in out.splitlines() if ": skipped 3: " in line]
    assert len(summary) == 1, out
    assert "p: build output modified 15 min ago" in summary[0] and "r: build output modified 1 min ago" in summary[0], summary
    # 40G: 10 min; p (15 min) goes, q (5 min) and r (1 min) stay.
    out = prune_at(40)
    assert pruned("p") and not pruned("q") and not pruned("r"), out
    assert "quiet window 10 min at 40.0G free" in out and ": skipped 2: " in out, out
    # 20G: only the hard checks and the 2 min floor; q goes, r (1 min) still waits.
    out = prune_at(20)
    assert pruned("q") and not pruned("r"), out
    assert "quiet window 2 min at 20.0G free" in out and ": skipped 2: r: build output modified" in out, out
    # A held slot lock is a hard check: it still protects the slot below 25G.
    age(volume / "mast-target-r")
    lock_r = open(f"{tmp}/remote-cargo-slot-r.lock", "a")
    fcntl.flock(lock_r, fcntl.LOCK_EX)
    try:
        out = prune_at(5)
        assert not pruned("r") and "r: remote-cargo slot lock" in out, out
    finally:
        lock_r.close()
    out = prune_at(5)
    assert pruned("r") and "r: " not in out.splitlines()[-1], out


# --slot --job-end: remote-cargo's runner, right after its job's exit marker. Only under the
# volume's trigger, only the slot's incremental caches, stale profiles and unused build units
# (debug/ only below the critical level), and output the finished job itself wrote does not count
# as recent.
# --slot --admit: remote-cargo's start holds the slot lock; recent output does not stop it, and
# debug/ goes only while the volume is below the admission floor.
with tempfile.TemporaryDirectory(prefix="mast-auto-prune-slot-") as directory:
    base = Path(directory)
    home, volume, tmp = base / "home", base / "volume", base / "tmp"
    for path in (home / "Work", volume, tmp):
        path.mkdir(parents=True)
    env = dict(os.environ, MAST_PRUNE_HOME=str(home), MAST_PRUNE_ROOT=str(volume),
               MAST_PRUNE_HOME_ROOT=str(base / "no-home"), REMOTE_CARGO_SLOT_PREFIX=f"{tmp}/remote-cargo-slot-",
               MAST_PRUNE_JOB_DIR=str(tmp), MAST_PRUNE_RUN_LOCK=f"{tmp}/run.lock",
               MAST_PRUNE_LOG=f"{volume}/prune.log")
    (base / "no-home").mkdir()
    target = volume / "mast-target-s"
    (home / "Work" / "mast-target-s").symlink_to(target)

    def fresh(minutes_ago):
        if target.exists():
            subprocess.run(["rm", "-rf", str(target)], check=True)
        make_target(target)
        age(target, time.time() - minutes_ago * 60)

    def slot_run(*extra):
        out = subprocess.run([sys.executable, "-I", str(script), "--slot", "s", *extra], env=env,
                             capture_output=True, text=True)
        assert out.returncode == 0, out.stderr + out.stdout
        return out.stdout

    def finished(job, seconds_ago):
        (tmp / "remote-cargo-slot-s.job").write_text(f"{job}\n")
        (tmp / f"{job}.exit").write_text("exit 0\n")
        when = time.time() - seconds_ago
        os.utime(tmp / f"{job}.exit", (when, when))

    huge = ("--min-free-gib", "1000000", "--target-free-gib", "1000000", "--critical-free-gib", "0")
    # Above the trigger: nothing is touched and nothing is logged.
    fresh(1)
    finished("j1", 0)
    assert slot_run("--job-end", "j1", "--min-free-gib", "0", "--target-free-gib", "0") == ""
    assert (target / "debug/incremental").is_dir() and not (volume / "prune.log").exists()
    # Under the trigger, output written by the finished job (1 min ago, before its exit marker):
    # incremental caches go (debug's and installed's), debug/ and the recent installed/ stay.
    out = slot_run("--job-end", "j1", *huge)
    assert not (target / "debug/incremental").exists() and not (target / "installed/incremental").exists(), out
    assert (target / "debug/deps").is_dir() and (target / "installed/deps").is_dir(), out
    assert "[job-end j1]" in (volume / "prune.log").read_text()
    # A stale profile goes too; debug/ does not above the critical level.
    fresh(3 * 24 * 60)
    out = slot_run("--job-end", "j1", *huge)
    assert not (target / "installed").exists() and (target / "debug/deps").is_dir(), out
    # Output newer than the job's exit marker is someone else's: the quiet window applies.
    fresh(0)
    finished("j2", 600)
    out = slot_run("--job-end", "j2", *huge)
    assert (target / "debug/incremental").is_dir() and "build output modified" in out, out
    # The slot moved on to another job: hands off.
    finished("j3", 0)
    (tmp / "remote-cargo-slot-s.job").write_text("j4\n")
    out = slot_run("--job-end", "j3", *huge)
    assert (target / "debug/incremental").is_dir() and "moved on from job j3 to j4" in out, out
    # A held slot lock (a start is admitting the next job) wins over the job-end pass.
    finished("j5", 0)
    lock = open(f"{tmp}/remote-cargo-slot-s.lock", "a")
    fcntl.flock(lock, fcntl.LOCK_EX)
    try:
        fresh(1)
        out = slot_run("--job-end", "j5", *huge)
        assert (target / "debug/incremental").is_dir() and "slot lock" in out, out
        # --admit runs while its own start holds that lock: recent output does not stop it, and
        # above the floor debug/ stays.
        out = slot_run("--admit", "--goal-kib", str(10 ** 12), "--floor-kib", "0")
        assert not (target / "debug/incremental").exists() and (target / "debug/deps").is_dir(), out
        assert "[admit]" in (volume / "prune.log").read_text()
        # Below the floor, debug/ goes as well; ui-flow output and other dirs never do.
        out = slot_run("--admit", "--goal-kib", str(10 ** 12), "--floor-kib", str(10 ** 12))
        assert not (target / "debug").exists(), out
        assert (target / "ui-flow/run/shot.png").exists() and (target / "tmp/keep").exists(), out
        # A process using the slot still stops an admission pass.
        fresh(1)
        user = subprocess.Popen(["sleep", "60"], cwd=target)
        try:
            out = slot_run("--admit", "--goal-kib", str(10 ** 12), "--floor-kib", str(10 ** 12))
            assert (target / "debug/incremental").is_dir() and f"pid {user.pid}" in out, out
        finally:
            user.kill()
    finally:
        lock.close()
    # The goal stops an admission pass: with it already met nothing goes.
    out = slot_run("--admit", "--goal-kib", "0", "--floor-kib", str(10 ** 12))
    assert (target / "debug/incremental").is_dir(), out
    # Below the critical level the job-end pass falls back to the whole debug/.
    fresh(1)
    finished("j6", 0)
    out = slot_run("--job-end", "j6", "--min-free-gib", "1000000", "--target-free-gib", "1000000",
                   "--critical-free-gib", "1000000", "--tight-free-gib", "1000000")
    assert not (target / "debug").exists() and (target / "ui-flow/run/shot.png").exists(), out
    # The checkout dir lock (remote-cargo's, for this slot's checkout) held: hands off.
    fresh(1)
    finished("j7", 0)
    dir_lock = open(f"{tmp}/dir-s.lock", "a")
    fcntl.flock(dir_lock, fcntl.LOCK_EX)
    try:
        out = slot_run("--job-end", "j7", "--dir-lock", f"{tmp}/dir-s.lock", *huge)
        assert (target / "debug/incremental").is_dir() and "checkout dir lock" in out, out
    finally:
        dir_lock.close()
    out = slot_run("--job-end", "j7", "--dir-lock", f"{tmp}/dir-s.lock", *huge)
    assert not (target / "debug/incremental").exists(), out

    # The sweep (cargo-sweep style): per package, the --sweep-keep (4) newest units and any unit
    # used since the job started stay; older surplus units and any unit unused for --sweep-days (3)
    # go, in Cargo's build-dir layout (build/<package>/<hash>/) and the older one (<name>-<hash>
    # entries across deps/, build/, .fingerprint/, grouped by hash).
    fresh(1)
    now = time.time()
    build = target / "debug/build"
    # big: 7 units; 0-1 used during the job (started 10 min ago), 2-6 before it.
    ages = [60, 120, 3600, 7200, 10800, 14400, 18000]
    for i, seconds in enumerate(ages):
        unit = build / "big" / f"{i:016x}"
        touch(unit / "fingerprint/lib-big", now - seconds)
        touch(unit / "out/blob", now - seconds)
        age(unit, now - seconds)
    # small: 1 unit, unused for 4 days: it goes even though it is its package's only one.
    unit = build / "small" / f"{99:016x}"
    touch(unit / "fingerprint/lib-small", now - 4 * 86400)
    age(unit, now - 4 * 86400)
    # old layout: a unit unused for 4 days (three entries, one hash) and a recent one.
    for name, seconds in (("oldy-aaaaaaaaaaaaaaaa", 4 * 86400), ("fresh-bbbbbbbbbbbbbbbb", 60)):
        for path in (f"deps/lib{name}.rlib", f"deps/{name}.d", f".fingerprint/{name}/lib-x"):
            touch(target / "debug" / path, now - seconds)
        age(target / "debug/.fingerprint" / name, now - seconds)
    deps_times = (target / "debug/deps").stat().st_mtime
    os.utime(build, (now - 18000, now - 18000))
    (tmp / "remote-cargo-slot-s.job").write_text("j8\n")
    (tmp / "j8.pid").write_text("1\n")
    os.utime(tmp / "j8.pid", (now - 600, now - 600))
    (tmp / "j8.exit").write_text("exit 0\n")
    out = slot_run("--job-end", "j8", *huge)
    kept = sorted(int(p.name, 16) for p in (build / "big").iterdir())
    assert kept == [0, 1, 2, 3], (kept, out)
    assert not (build / "small" / f"{99:016x}").exists(), out
    assert not list((target / "debug").glob("**/*oldy-aaaaaaaaaaaaaaaa*")), out
    assert len(list((target / "debug").glob("**/*fresh-bbbbbbbbbbbbbbbb*"))) == 3, out
    assert (target / "debug/deps").stat().st_mtime == deps_times, "the sweep changed deps/ times"
    assert "swept 7 stale build unit entries from debug/" in out and "freed)" in out, out
    assert not list(target.glob(".auto-prune-trash-*")), "trash left behind"
    # The keep rule is per package and target: a crate's lib, test-lib, integration tests and
    # examples are different units. Six targets, read but not rewritten by the job (relatime: they
    # look older than its start), all stay; of seven copies of one target the 4 newest stay. The
    # same holds on admission (since = now).
    def multi(n, target_name, hours):
        unit = build / "multi" / f"{n:016x}"
        touch(unit / "fingerprint" / f"{target_name}.json", now - hours * 3600)
        touch(unit / "out/blob", now - hours * 3600)
        age(unit, now - hours * 3600)
    targets_six = ["lib-multi", "test-lib-multi", "test-integration-test-a",
                   "test-integration-test-b", "example-x", "run-build-script-build-script-build"]
    for n, name in enumerate(targets_six):
        multi(n, name, 5 + n)
    for n in range(7):
        multi(100 + n, "test-integration-test-c", 1 + n)
    for mode in (("--job-end", "j8"), ("--admit", "--goal-kib", str(10 ** 12), "--floor-kib", "0")):
        out = slot_run(*mode, *huge)
        left = sorted(int(p.name, 16) for p in (build / "multi").iterdir())
        assert left == [0, 1, 2, 3, 4, 5, 100, 101, 102, 103], (mode, left, out)
    # The timer sweeps too, before deleting debug/ (the quiet window is its "since").
    out = subprocess.run([sys.executable, "-I", str(script), "--slots", "s", "--home-slots", "",
                          "--dry-run", "--min-free-gib", "1000000", "--target-free-gib", "1000000",
                          "--quiet-minutes", "0", "--tight-quiet-minutes", "0", "--critical-quiet-minutes", "0"],
                         env=env, capture_output=True, text=True).stdout
    assert "would delete debug/" in out, out

    # The shared sccache dir is trimmed to the cap, oldest mtime first (sccache stamps hits), at
    # job end (whatever the volume's free space) and on every timer run; entries from the last 10
    # minutes stay.
    cache = home / ".cache/sccache"
    for i, minutes in enumerate((300, 200, 100, 50, 5)):
        path = cache / str(i) / f"entry{i}"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"x" * 1048576)
        os.utime(path, (now - minutes * 60, now - minutes * 60))
    finished("j9", 0)
    out = slot_run("--job-end", "j9", "--min-free-gib", "0", "--target-free-gib", "0", "--sccache-cap", "3M")
    left = sorted(p.name for p in cache.rglob("entry*"))
    assert left == ["entry2", "entry3", "entry4"], (left, out)
    assert "over the 3M cap: deleted the 2 oldest entries" in (volume / "prune.log").read_text()
    out = subprocess.run([sys.executable, "-I", str(script), "--slots", "s", "--home-slots", "",
                          "--min-free-gib", "0", "--target-free-gib", "0", "--sccache-cap", "1M"],
                         env=env, capture_output=True, text=True).stdout
    assert sorted(p.name for p in cache.rglob("entry*")) == ["entry4"], out
    # The cap comes from SCCACHE_CACHE_SIZE by default; a held trim lock skips the trim.
    trim = open(cache / ".mast-trim.lock", "a")
    fcntl.flock(trim, fcntl.LOCK_EX)
    try:
        os.utime(cache / "4/entry4", (now - 3600, now - 3600))
        subprocess.run([sys.executable, "-I", str(script), "--slots", "s", "--home-slots", "",
                        "--min-free-gib", "0", "--target-free-gib", "0"],
                       env=dict(env, SCCACHE_CACHE_SIZE="1K"), check=True, capture_output=True)
        assert (cache / "4/entry4").exists(), "trimmed under a held trim lock"
    finally:
        trim.close()
    subprocess.run([sys.executable, "-I", str(script), "--slots", "s", "--home-slots", "",
                    "--min-free-gib", "0", "--target-free-gib", "0"],
                   env=dict(env, SCCACHE_CACHE_SIZE="1K"), check=True, capture_output=True)
    assert not (cache / "4/entry4").exists(), "SCCACHE_CACHE_SIZE was not the cap"

    # Usage: --slot needs exactly one mode, --admit needs both limits.
    for bad in (["--slot", "s"], ["--slot", "s", "--admit"], ["--job-end", "x"],
                ["--slot", "s", "--admit", "--job-end", "x", "--goal-kib", "1", "--floor-kib", "1"],
                ["--slot", "s", "--admit", "--goal-kib", "1", "--floor-kib", "1", "--dir-lock", "x"],
                ["--sccache-cap", "lots"]):
        out = subprocess.run([sys.executable, "-I", str(script), *bad], env=env, capture_output=True, text=True)
        assert out.returncode == 2, (bad, out.stderr)

print("desktop-auto-prune: ok")
