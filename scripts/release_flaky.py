#!/usr/bin/env python3
"""Flaky-test bookkeeping for scripts/run_release_tests.sh.

A flaky test is one that failed and then passed on retry. The release gate retries in place so one
load flake does not throw away a whole run, but every flaky pass is listed (FLAKY: section) and
recorded in the perf-gate stamp. A test that fails every attempt still fails the run.

  release_flaky.py junit   JUNIT_XML LIST          add nextest's flaky passes (from the JUnit report)
  release_flaky.py libtest LIST SUITE RETRIES -- CARGO_TEST_ARGS... -- [LIBTEST_ARGS...]
                                                   run a cargo test (libtest) command; when it fails,
                                                   rerun each failed test alone, up to RETRIES more
                                                   times, and add the ones that then pass to LIST
  release_flaky.py report  LIST MAX                print the FLAKY: section; exit 1 when more than
                                                   MAX tests were flaky (the run is then a failure)
  release_flaky.py json    LIST                    the list as a JSON array (for the stamp)

LIST is a JSON-lines file, one {"suite", "name", "attempts"} object per flaky test.
"""
import json
import os
import re
import subprocess
import sys
import xml.etree.ElementTree as ET

FLAKY_TAGS = ("flakyFailure", "flakyError")
FAIL_TAGS = ("failure", "error")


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
    """Failed test names from libtest output: the indented names in the last `failures:` list
    (the one after the captured output, just before `test result: FAILED`)."""
    names = []
    for block in re.findall(r"^failures:\n((?:    \S+\n)+)", text, re.M):
        names = block.split()
    if names:
        return names
    # No summary list (e.g. a run cut short); fall back to the per-test result lines.
    return re.findall(r"^test (\S+) \.\.\. FAILED$", text, re.M)


def run(cmd):
    """Run cmd, streaming its output, and return (exit code, output)."""
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                            errors="replace")
    chunks = []
    for line in proc.stdout:
        sys.stdout.write(line)
        sys.stdout.flush()
        chunks.append(line)
    return proc.wait(), "".join(chunks)


def cmd_libtest(argv):
    if len(argv) < 4 or argv[3] != "--" or "--" not in argv[4:]:
        sys.exit("usage: release_flaky.py libtest LIST SUITE RETRIES -- CARGO_TEST_ARGS... -- [LIBTEST_ARGS...]")
    list_path, suite, retries = argv[0], argv[1], int(argv[2])
    rest = argv[4:]
    split = rest.index("--")
    cargo, test_args = rest[:split], rest[split + 1:]
    code, text = run(cargo + ["--"] + test_args)
    if code == 0:
        return 0
    failed = libtest_failures(text)
    if not failed:
        # A build error, a crash or a timeout: nothing to retry test by test.
        print(f"{suite}: exit {code} with no failed test names; not retrying", file=sys.stderr)
        return code
    # Rerun each failure alone (fresh process, one thread), keeping the libtest flags but not the
    # name filters: --exact NAME selects exactly that test.
    flags = [a for a in test_args if a.startswith("-")]
    flaky, hard = [], []
    for name in failed:
        for attempt in range(2, retries + 2):
            print(f"\n{suite}: RETRY {attempt - 1}/{retries} {name}", flush=True)
            rcode, rtext = run(cargo + ["--"] + flags + ["--exact", name])
            # Exit 0 alone is not enough: a filter that matched nothing also exits 0.
            if rcode == 0 and re.search(rf"^test {re.escape(name)} \.\.\. ok$", rtext, re.M):
                flaky.append({"suite": suite, "name": name, "attempts": attempt})
                break
        else:
            hard.append(name)
    append(list_path, flaky)
    for entry in flaky:
        print(f"{suite}: FLAKY {entry['name']} passed on attempt {entry['attempts']}")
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
            print(f"release_flaky: no JUnit report at {args[0]}; no flaky tests recorded for nextest",
                  file=sys.stderr)
            return 0
        append(args[1], junit_flaky(args[0]))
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
