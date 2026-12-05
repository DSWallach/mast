#!/usr/bin/env python3
"""Flaky-test bookkeeping for scripts/run_release_tests.sh.

A flaky test is one that failed and then passed on retry. The release gate retries in place so one
load flake does not throw away a whole run, but every flaky pass is listed (FLAKY: section) and
recorded in the perf-gate stamp. A test that fails every attempt still fails the run.

  release_flaky.py junit   JUNIT_XML LIST          add nextest's flaky passes (from the JUnit report)
  release_flaky.py libtest LIST SUITE RETRIES TIMEOUT -- CARGO_TEST_ARGS... -- [LIBTEST_ARGS...]
                                                   run a cargo test (libtest) command; when it fails,
                                                   rerun each failed test alone, up to RETRIES more
                                                   times, and add the ones that then pass to LIST.
                                                   TIMEOUT (seconds) is one deadline for the run and
                                                   all its retries; on expiry the whole process group
                                                   is killed and the step fails (exit 124), never retried
  release_flaky.py report  LIST MAX                print the FLAKY: section; exit 1 when more than
                                                   MAX tests were flaky (the run is then a failure)
  release_flaky.py json    LIST                    the list as a JSON array (for the stamp)

LIST is a JSON-lines file, one {"suite", "name", "attempts"} object per flaky test.

Budget tests (names matching BUDGET_RE) are never retried: a budget that passes only on a retry is a
failure. libtest does not rerun them, and `junit` fails when nextest reports one as flaky (the release
profile sets retries = 0 for them, so that means the config drifted).
"""
import json
import os
import re
import signal
import subprocess
import sys
import threading
import time
import xml.etree.ElementTree as ET

FLAKY_TAGS = ("flakyFailure", "flakyError")
FAIL_TAGS = ("failure", "error")
BUDGET_RE = re.compile(r"budget|the_index_is_built_once_per_snapshot")


def append(path, entries):
    with open(path, "a") as f:
        for entry in entries:
            f.write(json.dumps(entry, sort_keys=True) + "\n")


def load(path):
    try:
        with open(path) as f:
            return [json.loads(line) for line in f if line.strip()]
    except FileNotFoundError:
        return []


def junit_flaky(xml_path):
    """Tests nextest retried that passed on a later attempt: a <testcase> with <flakyFailure> or
    <flakyError> children and no <failure>/<error>. A test that failed every attempt carries
    <failure> plus <rerunFailure> and is not flaky; nextest's own exit status fails the run."""
    out = []
    for case in ET.parse(xml_path).getroot().iter("testcase"):
        tags = [child.tag for child in case]
        if any(t in FAIL_TAGS for t in tags):
            continue
        reruns = sum(t in FLAKY_TAGS for t in tags)
        if reruns:
            out.append({"suite": "nextest", "name": f"{case.get('classname')} {case.get('name')}",
                        "attempts": reruns + 1})
    return out


def libtest_failures(text):
    """Failed test names from libtest output, or None when the failure cannot be retried test by
    test. Each test binary that fails ends with a `failures:` list of indented names (after the
    captured output) and `test result: FAILED. ... N failed`; with --no-fail-fast every binary runs,
    so there may be several. Retrying is only safe when every test binary Cargo launched
    (`     Running ...` lines) printed its `running N tests` banner and its summary, and the named
    failures account for every failed count. A binary that exits during start-up (before its
    banner), crashes or is killed mid-run breaks that, and its unrun tests would be lost."""
    launched = len(re.findall(r"^\s+Running \S.*\(.+\)$", text, re.M))
    started = len(re.findall(r"^running \d+ tests?$", text, re.M))
    finished = re.findall(r"^test result: (ok|FAILED)\..*?(\d+) failed", text, re.M)
    if not launched or not launched == started == len(finished):
        return None
    names = []
    for block in re.findall(r"^failures:\n((?:    \S+\n)+)", text, re.M):
        names += [n for n in block.split() if n not in names]
    if not names or len(names) != sum(int(n) for _, n in finished):
        return None
    return names


TIMED_OUT = 124
# Colour codes would hide the lines the parsers match (`     Running`, `test X ... ok`): runs force
# CARGO_TERM_COLOR=never, and any colour that still gets through (libtest --color=always) is stripped.
ANSI_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
KILL_GRACE = 5  # seconds between SIGTERM and SIGKILL for the process group
_running = []   # the process group being run, killed when this helper is told to stop


def kill_group(proc):
    """Terminate cmd and every descendant (they share its process group)."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(proc.pid, sig)
        except ProcessLookupError:
            return
        if sig == signal.SIGTERM:
            try:
                proc.wait(KILL_GRACE)
            except subprocess.TimeoutExpired:
                pass


def run(cmd, deadline):
    """Run cmd in its own process group, streaming its output, and return (exit code, output,
    timed out). The run ends at the deadline even if a descendant still holds stdout open: the
    whole group is killed and timed out is True. A run that timed out is a hard failure."""
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                            errors="replace", start_new_session=True,
                            env=dict(os.environ, CARGO_TERM_COLOR="never"))
    _running[:] = [proc]
    chunks = []

    def pump():
        for line in proc.stdout:
            sys.stdout.write(line)
            sys.stdout.flush()
            chunks.append(line)

    reader = threading.Thread(target=pump, daemon=True)
    reader.start()
    timed_out = False
    try:
        proc.wait(max(0.0, deadline - time.monotonic()))
        # Output is complete only when every holder of the pipe has closed it.
        reader.join(max(0.0, deadline - time.monotonic()))
        timed_out = reader.is_alive()
    except subprocess.TimeoutExpired:
        timed_out = True
    if timed_out:
        kill_group(proc)
        reader.join(KILL_GRACE)
    else:
        # Reap anything the command left behind in its group.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    _running.clear()
    return proc.wait(), ANSI_RE.sub("", "".join(chunks)), timed_out


def stop(signum, _frame):
    """Killed or interrupted: take the running test process group down too."""
    for proc in list(_running):
        kill_group(proc)
    sys.exit(128 + signum)


# Cargo's own report of a test binary that died, and only that: its diagnostic is "Caused by:" followed
# by an indented "process didn't exit successfully: `...` (signal: 6, SIGABRT: ...)". A signal mentioned
# in a test's captured output (e.g. "child exited (signal: 9 (SIGKILL))") is not a crash.
CRASH_RE = re.compile(r"^Caused by:\n\s+process didn't exit successfully: .*\(signal: \d+", re.M)


def terminal(suite, what, code, text, timed_out):
    """The exit code for an attempt that must end the step, or None when the attempt only passed or
    failed normally. A timeout, a run killed by a signal and a test binary that crashed are terminal
    on every attempt (first run or retry): retrying them could turn a crash into a pass."""
    if timed_out:
        print(f"{suite}: {what} timed out; the suite deadline covers the run and every retry, so "
              "the step fails", file=sys.stderr)
        return TIMED_OUT
    if code < 0:
        print(f"{suite}: {what} was killed by signal {-code}; the step fails", file=sys.stderr)
        return 128 - code
    if CRASH_RE.search(text):
        print(f"{suite}: {what}: a test binary crashed (killed by a signal); the step fails",
              file=sys.stderr)
        return code or 1
    return None


def cmd_libtest(argv):
    if len(argv) < 5 or argv[4] != "--" or "--" not in argv[5:]:
        sys.exit("usage: release_flaky.py libtest LIST SUITE RETRIES TIMEOUT -- CARGO_TEST_ARGS... -- [LIBTEST_ARGS...]")
    list_path, suite, retries = argv[0], argv[1], int(argv[2])
    deadline = time.monotonic() + float(argv[3])
    rest = argv[5:]
    split = rest.index("--")
    cargo, test_args = rest[:split], rest[split + 1:]
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, stop)
    code, text, timed_out = run(cargo + ["--"] + test_args, deadline)
    end = terminal(suite, "the run", code, text, timed_out)
    if end is not None:
        return end
    if code == 0:
        return 0
    failed = libtest_failures(text)
    if not failed:
        # A build error, or a binary that did not report: nothing to retry test by test.
        print(f"{suite}: exit {code} without a complete list of failed tests (build error, or a "
              "test binary that did not report); not retrying", file=sys.stderr)
        return code
    budget = [n for n in failed if BUDGET_RE.search(n)]
    if budget:
        print(f"{suite}: budget test(s) failed; budget tests are never retried: {' '.join(budget)}",
              file=sys.stderr)
        return code
    # Rerun each failure alone (fresh process, one thread), keeping the libtest flags but not the
    # name filters: --exact NAME selects exactly that test. Each flaky pass is recorded as soon as
    # it happens, so a later terminal attempt cannot lose it from the FLAKY: section.
    flags = [a for a in test_args if a.startswith("-")]
    hard = []
    for name in failed:
        for attempt in range(2, retries + 2):
            print(f"\n{suite}: RETRY {attempt - 1}/{retries} {name}", flush=True)
            rcode, rtext, timed_out = run(cargo + ["--"] + flags + ["--exact", name], deadline)
            end = terminal(suite, f"retry {attempt - 1} of {name}", rcode, rtext, timed_out)
            if end is not None:
                return end
            # Exit 0 alone is not enough: a filter that matched nothing also exits 0.
            if rcode == 0 and re.search(rf"^test {re.escape(name)} \.\.\. ok$", rtext, re.M):
                append(list_path, [{"suite": suite, "name": name, "attempts": attempt}])
                print(f"{suite}: FLAKY {name} passed on attempt {attempt}")
                break
            # Only an ordinary test failure (complete libtest output naming exactly this test) earns
            # another attempt. Anything else (a harness that exited early, e.g. process::exit(2), a
            # filter that ran nothing, a build error) ends the step.
            if libtest_failures(rtext) != [name]:
                print(f"{suite}: retry {attempt - 1} of {name} ended (exit {rcode}) without a complete "
                      "libtest report of that test failing; the step fails", file=sys.stderr)
                return rcode or 1
        else:
            hard.append(name)
    if hard:
        print(f"{suite}: failed on every attempt: {' '.join(hard)}", file=sys.stderr)
        return code
    return 0


def cmd_report(list_path, limit):
    entries = load(list_path)
    print(f"\nFLAKY: {len(entries)} test(s) failed and then passed on retry"
          + (f" (limit {limit})" if entries else ""))
    for e in entries:
        print(f"FLAKY:   [{e['suite']}] {e['name']} (passed on attempt {e['attempts']})")
    if len(entries) > limit:
        print(f"FLAKY: {len(entries)} flaky tests is more than the limit of {limit}; "
              "the run fails (something systemic, not one load flake)", file=sys.stderr)
        return 1
    return 0


def main(argv):
    if not argv:
        sys.exit(__doc__)
    cmd, args = argv[0], argv[1:]
    if cmd == "junit" and len(args) == 2:
        if not os.path.exists(args[0]):
            # Without the report the flaky tests cannot be listed, so the run cannot pass.
            print(f"release_flaky: no JUnit report at {args[0]}; cannot tell which nextest tests "
                  "passed only on retry", file=sys.stderr)
            return 1
        flaky = junit_flaky(args[0])
        append(args[1], flaky)
        budget = [e["name"] for e in flaky if BUDGET_RE.search(e["name"])]
        if budget:
            print(f"release_flaky: budget test(s) passed only on retry: {', '.join(budget)}; "
                  "a budget test must pass first time", file=sys.stderr)
            return 1
        return 0
    if cmd == "libtest":
        return cmd_libtest(args)
    if cmd == "report" and len(args) == 2:
        return cmd_report(args[0], int(args[1]))
    if cmd == "json" and len(args) == 1:
        print(json.dumps(load(args[0])))
        return 0
    sys.exit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
