#!/usr/bin/env python3
"""Stamp or check a macOS bundle's version against the Cargo workspace."""
import argparse
from pathlib import Path
import plistlib
import re

ROOT = Path(__file__).resolve().parent.parent
KEYS = ("CFBundleShortVersionString", "CFBundleVersion")


def workspace_version():
    section = None
    for line in (ROOT / "Cargo.toml").read_text().splitlines():
        line = line.strip()
        if line.startswith("["):
            section = line
        elif section == "[workspace.package]":
            match = re.fullmatch(r'version\s*=\s*"([^"\n]+)"\s*(?:#.*)?', line)
            if match:
                return match.group(1)
    raise SystemExit("workspace package version missing from Cargo.toml")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("plist", nargs="?")
    args = parser.parse_args()
    version = workspace_version()
    if not args.plist:
        if args.check:
            parser.error("--check requires a plist")
        print(version)
        return
    path = Path(args.plist)
    with path.open("rb") as source:
        plist = plistlib.load(source)
    if args.check:
        for key in KEYS:
            if plist.get(key) != version:
                raise SystemExit(f"{path}: {key} is {plist.get(key)!r}, expected {version!r}")
    else:
        for key in KEYS:
            plist[key] = version
        with path.open("wb") as dest:
            plistlib.dump(plist, dest, sort_keys=False)


if __name__ == "__main__":
    main()
