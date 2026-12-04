#!/bin/bash
# Use the release Info.plist: bare executables do not enforce the app's ATS policy.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BINARY="$1"
shift
BUNDLE="$(mktemp -d "${TMPDIR:-/tmp}/zeron-browser-fixture.XXXXXX")/Fixture.app"
trap 'rm -r "$(dirname "$BUNDLE")"' EXIT
mkdir -p "$BUNDLE/Contents/MacOS"
cp "$BINARY" "$BUNDLE/Contents/MacOS/fixture"
cp "$ROOT/dist/macos/Info.plist" "$BUNDLE/Contents/Info.plist"
python3 "$ROOT/scripts/macos-bundle-version.py" "$BUNDLE/Contents/Info.plist"
python3 "$ROOT/scripts/macos-bundle-version.py" --check "$BUNDLE/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :CFBundleExecutable fixture' "$BUNDLE/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :CFBundleIdentifier sh.zeron.browser-fixture' "$BUNDLE/Contents/Info.plist"
"$BUNDLE/Contents/MacOS/fixture" "$@"
