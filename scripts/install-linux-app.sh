#!/usr/bin/env bash
# Install a built Mast binary, its icons, and a desktop entry into the current
# user's ~/.local hierarchy for Linux desktop launchers.
#
# Usage: scripts/install-linux-app.sh [path/to/mast] [--commit <sha>] [--skip-perf-gate "<reason>"]
#
# Release gate: refuses a binary unless scripts/perf-gate.py finds a passing release+budget stamp
# (scripts/run_release_tests.sh) for the commit it was built from (--commit, default this
# checkout's HEAD). The real-data soak is macOS-only and not required here. Stamps written on the
# desktop build slots are copied with `scripts/perf-gate.py fetch desktop`. --skip-perf-gate
# "<reason>" installs anyway and appends the reason to docs/internal/perf-gate-overrides.md
# (commit it).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
skip_reason=""
commit=""
positional=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-perf-gate)
      [[ $# -ge 2 && -n "${2// }" ]] || { echo "--skip-perf-gate needs a reason" >&2; exit 2; }
      skip_reason=$2; shift 2 ;;
    --commit)
      [[ $# -ge 2 && -n "$2" ]] || { echo "--commit needs a commit" >&2; exit 2; }
      commit=$2; shift 2 ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) positional+=("$1"); shift ;;
  esac
done
[[ ${#positional[@]} -le 1 ]] || { echo "Usage: $0 [path/to/mast] [--commit <sha>] [--skip-perf-gate \"<reason>\"]" >&2; exit 2; }
BIN="${positional[0]:-$TARGET_DIR/installed/mast}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}"
BIN_DIR="$HOME/.local/bin"

if [[ ! -x "$BIN" ]]; then
  echo "Binary not found or not executable: $BIN" >&2
  echo "Build it first with: MAST_USAGE_BUILD_REVISION=\$(sh scripts/build-revision.sh) cargo build --profile installed -p mast" >&2
  exit 1
fi

gate="$ROOT/scripts/perf-gate.py"
if [[ -n "$skip_reason" ]]; then
  python3 -I "$gate" override ${commit:+--commit "$commit"} --reason "linux install: $skip_reason"
else
  python3 -I "$gate" check --release-only ${commit:+--commit "$commit"} || {
    echo "Install refused by the release gate. Run scripts/run_release_tests.sh (or scripts/perf-gate.py fetch desktop" >&2
    echo "for a run on a desktop slot), pass --commit <sha> if the binary is from another commit, or:" >&2
    echo "  $0 ... --skip-perf-gate \"<reason>\"" >&2
    exit 1
  }
fi

mkdir -p "$BIN_DIR"
STAGED_BIN="$(mktemp "$BIN_DIR/.mast.XXXXXXXX")"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGED_BIN" "$TMP_DIR"' EXIT

install -m 755 "$BIN" "$STAGED_BIN"
mv -f "$STAGED_BIN" "$BIN_DIR/mast"

for size in 16 32 64 128 256 512; do
  install -Dm644 "$ROOT/dist/brand/mast-icon-${size}.png" \
    "$DATA_DIR/icons/hicolor/${size}x${size}/apps/mast.png"
done
install -Dm644 "$ROOT/dist/brand/mast-icon.svg" \
  "$DATA_DIR/icons/hicolor/scalable/apps/mast.svg"

cat > "$TMP_DIR/mast.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=Mast
GenericName=Agent Workspace
Comment=Run a team of coding agents from one outline of your work
Exec=$BIN_DIR/mast %U
TryExec=$BIN_DIR/mast
Icon=mast
Terminal=false
Categories=Development;IDE;
Keywords=mast;ai;agent;claude;codex;coding;
MimeType=x-scheme-handler/mast;
StartupNotify=true
StartupWMClass=zeron
EOF

mkdir -p "$DATA_DIR/applications"
if command -v desktop-file-install >/dev/null 2>&1; then
  desktop-file-install --dir="$DATA_DIR/applications" "$TMP_DIR/mast.desktop"
else
  install -Dm644 "$TMP_DIR/mast.desktop" "$DATA_DIR/applications/mast.desktop"
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$DATA_DIR/applications" || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$DATA_DIR/icons/hicolor" || true
fi

echo "Installed $BIN_DIR/mast and $DATA_DIR/applications/mast.desktop"
