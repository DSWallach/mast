#!/usr/bin/env python3
"""Exercise bundle stamping and mismatch detection without macOS tools."""
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/macos-bundle-version.py"


class BundleVersionTest(unittest.TestCase):
    def test_templates_and_existing_bundles(self):
        version = subprocess.check_output(["python3", str(SCRIPT)], text=True).strip()
        with tempfile.TemporaryDirectory() as temp:
            for name in ("Info.plist", "Info-dev.plist"):
                with (ROOT / "dist/macos" / name).open("rb") as source:
                    original = plistlib.load(source)
                path = Path(temp) / name
                # Exercise both template values and a previously installed version.
                for prior in (None, "0.1.0"):
                    values = dict(original)
                    if prior:
                        values["CFBundleShortVersionString"] = prior
                        values["CFBundleVersion"] = prior
                    with path.open("wb") as target:
                        plistlib.dump(values, target)
                    subprocess.run(["python3", str(SCRIPT), str(path)], check=True)
                    subprocess.run(["python3", str(SCRIPT), "--check", str(path)], check=True)
                    with path.open("rb") as source:
                        stamped = plistlib.load(source)
                    for key in ("CFBundleShortVersionString", "CFBundleVersion"):
                        self.assertEqual(stamped[key], version)
                        damaged = dict(stamped)
                        damaged[key] = "0.0.0"
                        with path.open("wb") as target:
                            plistlib.dump(damaged, target)
                        result = subprocess.run(["python3", str(SCRIPT), "--check", str(path)], capture_output=True)
                        self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(stamped["CFBundleIdentifier"], original["CFBundleIdentifier"])


if __name__ == "__main__":
    unittest.main()
