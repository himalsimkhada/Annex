#!/bin/bash
# Quick rebuild for testing on this Mac: builds the app with the `fast`
# profile and swaps the binary into the installed Annex.app, re-signed with
# the same identity so macOS keeps the Screen Recording permission.
# Skips bundling. For a release, use `cargo tauri build` or release.sh.
#
# Usage: tools/mac/dev-install.sh   (APPLE_SIGNING_IDENTITY overrides "Annex Dev")
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
APP="${APP:-/Applications/Annex.app}"
IDENTITY="${APPLE_SIGNING_IDENTITY:-Annex Dev}"
if [ ! -d "$APP" ]; then
  echo "No $APP yet: install one full build (cargo tauri build) first." >&2
  exit 1
fi
cargo build --manifest-path "$ROOT/Cargo.toml" --profile fast -p annex-mac-app --features tauri/custom-protocol
pkill -x annex || true
cp "$ROOT/target/fast/annex" "$APP/Contents/MacOS/annex"
codesign --force --options runtime --sign "$IDENTITY" "$APP"
sleep 1
open "$APP"
echo "Installed and started $APP"
