#!/usr/bin/env python3
"""Perf-gate stamp: written by run_release_tests.sh and perf-soak.sh, required by
install-macos-app.sh (HANDOFF "Perf gate before every install").

  perf-gate.py write  --section release_tests|soak --json '<object or "pass">'
  perf-gate.py check  [--commit SHA] [--binary PATH] [--release-only] [--main REF]
  perf-gate.py fetch  HOST
  perf-gate.py override [--commit SHA] --reason TEXT

Users: install-macos-app.sh (full gate), install-linux-app.sh and land-main.sh (--release-only).

A stamp is target/perf-gate/<commit>.json:
  {"commit", "time", "release_tests": "pass", "release_selection", "release_base", "host",
   "budget_tests": [...], "flaky_tests": [{"suite", "name", "attempts"}...], "flaky_count",
   "soak": {"pass": true, "mode": "real", "candidate_sha256", cpu_pct, steady_cpu_pct,
            "rss_mb", "git_spawns_per_min", "baseline": {...}}}

`check` passes when a stamp for the commit (default HEAD) has release_tests == "pass" and a passing
real-data soak, or when the newest such stamp is for an ancestor commit and every change since is
to docs/**, CHANGELOG.md, crates/*/tests/** or scripts/tests/**, or is a version-only release bump (every changed line
of Cargo.toml, crates/*/Cargo.toml and Cargo.lock is a `version = "..."` line). With --binary the
soaked candidate must be byte-identical to the binary being installed. --release-only skips the soak
(landing on main, Linux installs). --main REF also requires the release run to have covered every
change since REF: its recorded base commit must be an ancestor of REF, or it selected everything.

`fetch HOST` copies release-test stamps written on the desktop build slots
(~/Work/mast-wt-build-*/target/perf-gate/*.json on HOST, over `ssh -o BatchMode=yes`) into the local
stamp directory.

flaky_tests lists the tests that failed and then passed on retry in the release run (the run's
FLAKY: section). They do not refuse the gate (the run already failed if there were too many), but
`check` prints them so land-main.sh and install logs keep them.
Exit: 0 ok, 1 gate not satisfied (reasons printed), 2 usage/environment error, 3 write skipped
(dirty tree: a stamp for HEAD would not describe the tested code).
"""
import argparse
import contextlib
import datetime
import fcntl
import fnmatch
import hashlib
import json
import io
import os
import platform
import re
import shlex
import subprocess
import sys
import tempfile

ROOT = os.environ.get("MAST_PERF_GATE_REPO") or subprocess.run(
    ["git", "-C", os.path.dirname(os.path.abspath(__file__)), "rev-parse", "--show-toplevel"],
    capture_output=True, text=True).stdout.strip()
STAMP_DIR = os.environ.get("MAST_PERF_GATE_DIR") or os.path.join(ROOT, "target", "perf-gate")
OVERRIDES = os.environ.get("MAST_PERF_GATE_OVERRIDES_FILE") or os.path.join(
    ROOT, "docs", "internal", "perf-gate-overrides.md")
TEST_ONLY = ("docs/**", "CHANGELOG.md", "crates/*/tests/**", "scripts/tests/**")
VERSION_FILES = ("Cargo.toml", "crates/*/Cargo.toml", "Cargo.lock")
RELEASE_FIELDS = ("release_tests", "release_selection", "release_base", "budget_tests", "host",
                  "flaky_tests", "flaky_count")
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
# Dot-prefixed so `check` (which lists *.json) never reads it.
LOCK_NAME = ".perf-gate.lock"


def git(*args):
    out = subprocess.run(["git", "-C", ROOT, *args], capture_output=True, text=True)
    return out.returncode, out.stdout.strip()


def head():
    code, sha = git("rev-parse", "HEAD")
    if code:
        sys.exit("perf-gate: not a git checkout")
    return sha


def resolve(ref):
    """The full commit id for ref (default HEAD); exits 2 when it names no commit."""
    if not ref:
        return head()
    code, sha = git("rev-parse", "--verify", "--quiet", ref + "^{commit}")
    if code or not sha:
        print(f"perf-gate: {ref} is not a commit in {ROOT}", file=sys.stderr)
        sys.exit(2)
    return sha


def now():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def load(commit):
    try:
        with open(os.path.join(STAMP_DIR, commit + ".json")) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def test_only(paths):
    return all(any(fnmatch.fnmatchcase(p, pat) for pat in TEST_ONLY) for p in paths)


def workspace_version(commit):
    """[workspace.package] version of the root Cargo.toml at commit, or None."""
    code, text = git("show", f"{commit}:Cargo.toml")
    if code:
        return None
    section = None
    for line in text.splitlines():
        line = line.strip()
        if line.startswith("["):
            section = line
        elif section == "[workspace.package]":
            m = re.match(r'version\s*=\s*"([^"]+)"\s*$', line)
            if m:
                return m[1]
    return None


def version_only(old, new, paths):
    """True when every change from old to new in paths is the workspace version moving from its
    version at old to its version at new (the release bump made after the tests ran)."""
    before, after = workspace_version(old), workspace_version(new)
    if not before or not after or before == after:
        return False
    code, diff = git("diff", "-U0", "--no-color", "--no-ext-diff", f"{old}..{new}", "--", *paths)
    if code:
        return False
    want = {"-": f'version = "{before}"', "+": f'version = "{after}"'}
    for line in diff.splitlines():
        if line.startswith(("+++", "---")) or not line[:1] in ("+", "-"):
            continue
        if line[1:].strip() != want[line[0]]:
            return False
    return True


def unexplained(old, new, paths):
    """The paths changed from old to new that the ancestor rule does not allow."""
    return [p for p in paths if not test_only([p]) and not (
        any(fnmatch.fnmatchcase(p, pat) for pat in VERSION_FILES) and version_only(old, new, [p]))]


def covers_main(stamp, main_sha):
    """Did the release run test every change since main? Its base must be in main, or it ran all."""
    selection = str(stamp.get("release_selection") or "")
    if selection == "all" or selection.startswith("all "):
        return None
    base = stamp.get("release_base")
    if not base:
        return ("the release run recorded no base commit (stamp written before the main gate); "
                "re-run scripts/run_release_tests.sh origin/main")
    if git("merge-base", "--is-ancestor", base, main_sha)[0] != 0:
        return (f"the release run diffed against {base[:9]}, which is not in main {main_sha[:9]}, "
                "so it may not cover the branch; re-run scripts/run_release_tests.sh origin/main")
    return None


def problems(stamp, binary_hash, release_only=False, main_sha=None):
    """Why this stamp does not satisfy the gate (empty list = satisfied)."""
    missing = []
    if stamp.get("release_tests") != "pass":
        missing.append("release tests did not pass (run scripts/run_release_tests.sh)")
    elif not stamp.get("budget_tests"):
        missing.append("no budget-test results in the stamp")
    elif main_sha:
        gap = covers_main(stamp, main_sha)
        if gap:
            missing.append(gap)
    if release_only:
        return missing
    soak = stamp.get("soak")
    if not isinstance(soak, dict) or not soak.get("pass"):
        missing.append("no passing soak (run scripts/perf-soak.sh <candidate> --baseline <installed> --real)")
    elif soak.get("mode") != "real":
        missing.append(f"soak ran on {soak.get('mode')!r} data; the gate needs --real")
    elif not soak.get("baseline"):
        missing.append("soak had no baseline binary")
    elif binary_hash and soak.get("candidate_sha256") != binary_hash:
        missing.append("the binary being installed is not the one that was soaked (hash differs); re-soak it")
    return missing


@contextlib.contextmanager
def stamp_lock():
    """Serialize stamp writers across processes (run_release_tests.sh and perf-soak.sh can run
    at once). flock is released when the descriptor closes, including on a crash."""
    os.makedirs(STAMP_DIR, exist_ok=True)
    fd = os.open(os.path.join(STAMP_DIR, LOCK_NAME), os.O_RDWR | os.O_CREAT, 0o644)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def write_stamp(commit, stamp):
    """Replace the stamp atomically. The temp file is unique to this writer, so two writers
    never share one partly written file."""
    fd, tmp = tempfile.mkstemp(prefix=f".{commit}.", suffix=".tmp", dir=STAMP_DIR)
    with os.fdopen(fd, "w") as f:
        json.dump(stamp, f, indent=2, sort_keys=True)
        f.write("\n")
    os.chmod(tmp, 0o644)
    os.replace(tmp, os.path.join(STAMP_DIR, commit + ".json"))


def cmd_write(args):
    code, dirty = git("status", "--porcelain", "--untracked-files=no")
    if dirty:
        print("perf-gate: tracked changes present; not writing a stamp for HEAD", file=sys.stderr)
        return 3
    commit = head()
    value = args.json
    try:
        value = json.loads(value)
    except ValueError:
        pass
    # Read-merge-write under the lock: the stamp is re-read after the lock is taken, so the
    # section this writer does not own (written by a concurrent run) is kept.
    with stamp_lock():
        stamp = load(commit) or {}
        stamp.update({"commit": commit, "time": now()})
        if args.section == "release_tests":
            stamp["release_tests"] = value["result"]
            stamp["release_selection"] = value.get("selection")
            stamp["release_base"] = value.get("base")
            stamp["budget_tests"] = value.get("budget_tests", [])
            stamp["flaky_tests"] = value.get("flaky_tests", [])
            stamp["flaky_count"] = len(stamp["flaky_tests"])
            stamp["host"] = platform.system()
        else:
            stamp["soak"] = value
        write_stamp(commit, stamp)
    print(f"perf-gate: stamped {commit[:9]} ({args.section})")
    if args.section == "release_tests":
        print_flaky(stamp)
    return 0


def print_flaky(stamp):
    """Name the tests that passed only on retry in the release run, if any."""
    flaky = stamp.get("flaky_tests") or []
    if not flaky:
        return
    print(f"perf-gate: {len(flaky)} flaky test(s) passed on retry in the release run "
          f"of {str(stamp.get('commit', ''))[:9]}:")
    for t in flaky:
        print(f"perf-gate:   FLAKY [{t.get('suite')}] {t.get('name')} (attempt {t.get('attempts')})")


def cmd_check(args):
    commit = resolve(args.commit)
    main_sha = resolve(args.main) if args.main else None
    binary_hash = None
    if args.binary:
        try:
            binary_hash = sha256(args.binary)
        except OSError as error:
            print(f"perf-gate: cannot read {args.binary}: {error}", file=sys.stderr)
            return 2
    what = "release and budget tests" if args.release_only else "release tests and soak"
    label = f"{commit[:9]}" if args.commit else f"HEAD {commit[:9]}"

    def bad(stamp):
        return problems(stamp, binary_hash, args.release_only, main_sha)

    stamp = load(commit)
    if stamp is not None:
        missing = bad(stamp)
        if not missing:
            print(f"perf-gate: ok ({what}; stamp for {label})")
            print_flaky(stamp)
            return 0
        report = [f"stamp for {label}:"] + ["  - " + m for m in missing]
    else:
        report = [f"no stamp for {label} in {STAMP_DIR}"]
    # An earlier stamp is acceptable when only tests/docs changed since, or the version was bumped.
    candidates = []
    if os.path.isdir(STAMP_DIR):
        for name in os.listdir(STAMP_DIR):
            if not name.endswith(".json") or name.startswith(".") or name[:-5] == commit:
                continue
            sha = name[:-5]
            if git("merge-base", "--is-ancestor", sha, commit)[0] != 0:
                continue
            other = load(sha)
            if other and not bad(other):
                candidates.append((other.get("time", ""), sha))
    for _, sha in sorted(candidates, reverse=True):
        _, changed = git("diff", "--name-only", f"{sha}..{commit}")
        paths = [p for p in changed.splitlines() if p]
        rest = unexplained(sha, commit, paths)
        if not rest:
            print(f"perf-gate: ok ({what}; stamp for {sha[:9]}; {len(paths)} file(s) since are "
                  "docs/tests only or the version bump)")
            print_flaky(load(sha))
            return 0
        report.append(f"earlier stamp {sha[:9]} is stale: {len(rest)} file(s) changed since, e.g. {rest[0]}")
    print("perf-gate: REFUSED. Missing:\n" + "\n".join(report), file=sys.stderr)
    return 1


# Runs on the build host under `sh`: a tar of every slot worktree's stamps (nothing when none).
FETCH_SCRIPT = """cd "$HOME/Work" 2>/dev/null || exit 0
set -- mast-wt-build-*/target/perf-gate/*.json
[ -e "$1" ] || exit 0
exec tar -cf - "$@"
"""


def merge_fetched(commit, remote):
    """Take the release-test section of a fetched stamp unless the local one already passed.
    Returns True when the local stamp changed."""
    if remote.get("release_tests") != "pass":
        return False
    with stamp_lock():
        local = load(commit) or {}
        if local.get("release_tests") == "pass" and local.get("time", "") >= remote.get("time", ""):
            return False
        local.update({k: remote.get(k) for k in RELEASE_FIELDS})
        local["commit"] = commit
        local["time"] = max(local.get("time", ""), remote.get("time", ""))
        local["fetched_from"] = remote.get("_source")
        write_stamp(commit, local)
    return True


def cmd_fetch(args):
    import tarfile
    command = os.environ.get("MAST_PERF_GATE_FETCH_CMD")
    command = shlex.split(command) if command else ["ssh", "-o", "BatchMode=yes", args.host, "sh", "-s"]
    try:
        out = subprocess.run(command, input=FETCH_SCRIPT.encode(), capture_output=True, timeout=120)
    except (OSError, subprocess.TimeoutExpired) as error:
        print(f"perf-gate: fetch from {args.host} failed: {error}", file=sys.stderr)
        return 2
    if out.returncode:
        print(f"perf-gate: fetch from {args.host} failed (exit {out.returncode}): "
              f"{out.stderr.decode(errors='replace').strip()}", file=sys.stderr)
        return 2
    taken = seen = 0
    if out.stdout:
        try:
            archive = tarfile.open(fileobj=io.BytesIO(out.stdout))
            members = archive.getmembers()
        except tarfile.TarError as error:
            print(f"perf-gate: fetch from {args.host}: unreadable archive: {error}", file=sys.stderr)
            return 2
        for member in members:
            commit = os.path.basename(member.name)[:-5]
            if not member.isfile() or not member.name.endswith(".json") or not SHA_RE.match(commit):
                continue
            try:
                remote = json.load(archive.extractfile(member))
            except (ValueError, AttributeError):
                continue
            if not isinstance(remote, dict) or remote.get("commit") != commit:
                continue
            seen += 1
            remote["_source"] = f"{args.host}:~/Work/{member.name}"
            taken += merge_fetched(commit, remote)
    print(f"perf-gate: fetched {seen} stamp(s) from {args.host}, {taken} new or updated in {STAMP_DIR}")
    return 0


def cmd_override(args):
    reason = " ".join(args.reason.split())
    if not reason:
        print("perf-gate: --skip-perf-gate needs a reason", file=sys.stderr)
        return 2
    os.makedirs(os.path.dirname(OVERRIDES), exist_ok=True)
    new = not os.path.exists(OVERRIDES)
    with open(OVERRIDES, "a") as f:
        if new:
            f.write("# Perf-gate overrides\n\nOne line per install that skipped the gate: time, HEAD, reason.\n\n")
        f.write(f"- {now()} {resolve(args.commit)} {reason}\n")
    print(f"perf-gate: override recorded in {OVERRIDES}; commit it")
    return 0


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    w = sub.add_parser("write")
    w.add_argument("--section", choices=["release_tests", "soak"], required=True)
    w.add_argument("--json", required=True)
    c = sub.add_parser("check")
    c.add_argument("--binary")
    c.add_argument("--commit")
    c.add_argument("--release-only", action="store_true")
    c.add_argument("--main")
    f = sub.add_parser("fetch")
    f.add_argument("host")
    o = sub.add_parser("override")
    o.add_argument("--commit")
    o.add_argument("--reason", required=True)
    args = ap.parse_args()
    return {"write": cmd_write, "check": cmd_check, "fetch": cmd_fetch,
            "override": cmd_override}[args.cmd](args)


if __name__ == "__main__":
    sys.exit(main())
