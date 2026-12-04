#!/usr/bin/env bash
# Package a separately built launcher executable with workspace bundle versions.
# Usage: package-macos-launcher.sh <executable> <new app path> <bundle id> <display name>
set -euo pipefail
[[ $# == 4 ]] || { echo "Usage: $0 <executable> <new app path> <bundle id> <display name>" >&2; exit 2; }
binary=$1 app=$2 bundle_id=$3 name=$4
[[ -f "$binary" && ! -e "$app" && ! -L "$app" && "$bundle_id" =~ ^[A-Za-z0-9.-]+$ && -n "$name" ]] || {
  echo "Invalid executable, existing app path, bundle ID or display name" >&2; exit 1;
}
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$app/Contents/MacOS"
install -m 755 "$binary" "$app/Contents/MacOS/launcher"
python3 - "$app/Contents/Info.plist" "$bundle_id" "$name" <<'PY'
import plistlib, sys
with open(sys.argv[1], "wb") as f:
    plistlib.dump({"CFBundleExecutable": "launcher", "CFBundleIdentifier": sys.argv[2],
                   "CFBundleName": sys.argv[3], "CFBundleDisplayName": sys.argv[3],
                   "CFBundlePackageType": "APPL", "LSUIElement": True}, f)
PY
python3 "$root/scripts/macos-bundle-version.py" "$app/Contents/Info.plist"
python3 "$root/scripts/macos-bundle-version.py" --check "$app/Contents/Info.plist"
"${MAST_CODESIGN:-codesign}" --force --sign - --identifier "$bundle_id" "$app"
