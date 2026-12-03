#!/usr/bin/env python3
"""Verify desktop-auto-prune deletes only idle slots' build output and skips busy slots."""
import fcntl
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
    for slot in "abcdefg":
        target = volume / f"mast-target-{slot}"
        make_target(target)
        (home / "Work" / f"mast-target-{slot}").symlink_to(target)
        (home / "Work" / f"mast-wt-build-{slot}" / "src").mkdir(parents=True)
        targets[slot] = target
    # c: recent output; f: a held Cargo lock; g: an installed profile still in use.
    touch(targets["c"] / "debug/deps/libnew-0123456789abcdef.rlib", time.time())
    now = time.time()
    os.utime(targets["g"] / "installed/deps", (now - 7200, now - 7200))
    os.utime(targets["g"] / "installed", (now - 7200, now - 7200))
    env = dict(os.environ, MAST_PRUNE_HOME=str(home), MAST_PRUNE_ROOT=str(volume),
               REMOTE_CARGO_SLOT_PREFIX=f"{tmp}/remote-cargo-slot-", MAST_PRUNE_JOB_DIR=str(tmp),
               MAST_PRUNE_RUN_LOCK=f"{tmp}/run.lock", MAST_PRUNE_LOG=f"{volume}/prune.log")

    def run(*extra):
        out = subprocess.run([sys.executable, "-I", str(script), "--slots", "a b c d e f g",
                              *extra], env=env, capture_output=True, text=True)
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
    huge = ("--min-free-gib", "1000000", "--target-free-gib", "1000000")
    try:
        out = run("--dry-run", *huge)
        assert "slot a" in out and "would delete debug/" in out, out
        assert all((targets[s] / "debug").is_dir() for s in "abcdefg"), "dry run deleted"

        out = run(*huge)
        assert "skip slot b" in out and "slot lock" in out, out
        assert "skip slot c" in out and "modified 0 min ago" in out, out
        assert "skip slot d" in out and "job job-d is running" in out, out
        assert "skip slot e" in out and f"pid {user.pid}" in out, out
        assert "skip slot f" in out and "Cargo lock" in out, out
        for slot in "bcdef":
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
        slot_b.close()
        cargo_f.close()

print("desktop-auto-prune: ok")
