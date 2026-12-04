#!/usr/bin/env python3
"""Exercise installer staging on non-macOS with stand-ins for system tools."""
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class InstallerTest(unittest.TestCase):
    def test_launcher_packaging(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            binary = base / "launcher"
            binary.write_bytes(b"launcher")
            sign = base / "codesign"
            sign.write_text("#!/bin/sh\nexit 0\n")
            sign.chmod(0o755)
            app = base / "Mast with TypeSafe.app"
            subprocess.run(["bash", str(ROOT / "scripts/package-macos-launcher.sh"), str(binary),
                            str(app), "local.mast.typesafe-launcher", "Mast with TypeSafe"],
                           env=dict(os.environ, MAST_CODESIGN=str(sign)), check=True)
            subprocess.run(["python3", str(ROOT / "scripts/macos-bundle-version.py"), "--check",
                            str(app / "Contents/Info.plist")], check=True)
            self.assertEqual((app / "Contents/MacOS/launcher").read_bytes(), b"launcher")

    def test_success_and_plist_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            contents = base / "Mast.app/Contents"
            (contents / "MacOS").mkdir(parents=True)
            old_binary = contents / "MacOS/mast"
            old_binary.write_bytes(b"old binary")
            candidate = base / "candidate"
            candidate.write_bytes(b"new binary")
            plist = contents / "Info.plist"
            original = {"CFBundleExecutable": "mast", "CFBundleIdentifier": "old",
                        "CFBundleShortVersionString": "0.1.0", "CFBundleVersion": "0.1.0",
                        "CFBundleURLTypes": [{"CFBundleURLSchemes": ["mast"]}]}
            with plist.open("wb") as f:
                plistlib.dump(original, f)
            before = plist.read_bytes()
            buddy = base / "buddy"
            buddy.write_text('''#!/usr/bin/env python3
import os, plistlib, sys
if os.environ.get("FAIL_BUDDY"):
    sys.exit(1)
command, path = sys.argv[2], sys.argv[3]
with open(path, "rb") as f: data = plistlib.load(f)
if command.startswith("Set :"):
    key, value = command[5:].split(" ", 1)
    data[key] = value
    with open(path, "wb") as f: plistlib.dump(data, f)
elif command.startswith("Print :CFBundleURLTypes"):
    print("Array {\\n    mast\\n}")
else:
    sys.exit(1)
''')
            buddy.chmod(0o755)
            noop = base / "noop"
            noop.write_text("#!/bin/sh\nexit 0\n")
            noop.chmod(0o755)
            env = dict(os.environ, MAST_PLIST_BUDDY=str(buddy), MAST_CODESIGN=str(noop),
                       MAST_LSREGISTER=str(noop), MAST_PERF_GATE_DIR=str(base / "gate"),
                       MAST_PERF_GATE_OVERRIDES_FILE=str(base / "overrides"))
            command = ["bash", str(ROOT / "scripts/install-macos-app.sh"), str(candidate),
                       str(contents.parent), "computer.mikey.mast.dev", "--skip-perf-gate", "test"]
            failed = subprocess.run(command, env=dict(env, FAIL_BUDDY="1"), capture_output=True)
            self.assertNotEqual(failed.returncode, 0)
            self.assertEqual(old_binary.read_bytes(), b"old binary")
            self.assertEqual(plist.read_bytes(), before)
            subprocess.run(command, env=env, check=True, capture_output=True)
            self.assertEqual(old_binary.read_bytes(), b"new binary")
            with plist.open("rb") as f:
                installed = plistlib.load(f)
            version = subprocess.check_output(["python3", str(ROOT / "scripts/macos-bundle-version.py")], text=True).strip()
            self.assertEqual(installed["CFBundleShortVersionString"], version)
            self.assertEqual(installed["CFBundleVersion"], version)
            self.assertEqual(installed["CFBundleIdentifier"], "computer.mikey.mast.dev")


if __name__ == "__main__":
    unittest.main()
