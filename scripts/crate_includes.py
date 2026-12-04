"""Files outside a crate that Rust sources compile in with include_str!/include_bytes!.

Used by scripts/run_release_tests.sh (package selection) and scripts/perf-gate.py (the test-only
ancestor rule): a change to such a file (e.g. docs/artifact-kit/*.json) changes the crates that
include it, so it must select them and must not count as docs-only.
"""
import os
import posixpath
import re
import subprocess

INCLUDE = re.compile(r'include_(?:str|bytes)!\s*\(\s*"((?:[^"\\]|\\.)*)"\s*\)')


def _git(root, *args):
    return subprocess.run(["git", "-C", root, *args], capture_output=True).stdout


def included_files(root, commit=None):
    """{repo-relative included path: {repo-relative .rs file that includes it}}.

    Reads the working tree (tracked .rs files) when commit is None, else the tree at commit.
    """
    spec = [commit] if commit else []
    listing = _git(root, "grep", "-z", "-l", "-E", r"include_(str|bytes)!", *spec, "--", "*.rs")
    result = {}
    for entry in os.fsdecode(listing).split("\0"):
        if not entry:
            continue
        path = entry[len(commit) + 1:] if commit and entry.startswith(commit + ":") else entry
        if commit:
            text = os.fsdecode(_git(root, "show", f"{commit}:{path}"))
        else:
            try:
                with open(os.path.join(root, path), encoding="utf-8", errors="replace") as f:
                    text = f.read()
            except OSError:
                continue
        for literal in INCLUDE.findall(text):
            target = posixpath.normpath(posixpath.join(posixpath.dirname(path), literal))
            if not target.startswith("../"):
                result.setdefault(target, set()).add(path)
    return result
