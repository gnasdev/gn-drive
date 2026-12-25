#!/usr/bin/env bash
# Build a .app bundle for the SwiftUI app + CLI binary.
#
#   scripts/bundle-app.sh [release|debug] [version]
#
# ARCH=arm64 builds for that CPU on a machine with another one.
#
# Produces dist/GNDrive.app with both executables inside (the app binary as
# CFBundleExecutable, the CLI as gn-drive for launchd/service use).
set -euo pipefail

CONFIG="${1:-release}"
VERSION="${2:-dev}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

# Inject the release version into the binary, restoring the "dev" marker after.
VFILE="Sources/GNDriveCore/BuildVersion.swift"
cp "$VFILE" "$VFILE.bak"
trap 'mv "$VFILE.bak" "$VFILE"' EXIT
sed -i '' "s/\"dev\"/\"$VERSION\"/" "$VFILE"

BUILD=(-c "$CONFIG" ${ARCH:+--arch "$ARCH"})
swift build "${BUILD[@]}" --product GNDriveApp
swift build "${BUILD[@]}" --product gn-drive

BIN_DIR="$(swift build "${BUILD[@]}" --show-bin-path)"
APP_DIR="$ROOT/dist/GNDrive.app"

rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS"

cp "$BIN_DIR/GNDriveApp" "$APP_DIR/Contents/MacOS/GNDriveApp"
cp "$BIN_DIR/gn-drive" "$APP_DIR/Contents/MacOS/gn-drive"

# Ship rclone inside the bundle — the app must not depend on system rclone.
RCLONE_SRC="${RCLONE_SRC:-$(command -v rclone || true)}"
if [ -z "$RCLONE_SRC" ] || [ ! -x "$RCLONE_SRC" ]; then
    echo "✗ rclone not found; install it or set RCLONE_SRC=/path/to/rclone" >&2
    exit 1
fi
cp "$RCLONE_SRC" "$APP_DIR/Contents/MacOS/rclone"
chmod u+w "$APP_DIR/Contents/MacOS/rclone"
# An rclone for another CPU cannot run here.
echo "  bundled rclone: $RCLONE_SRC ($("$APP_DIR/Contents/MacOS/rclone" version 2>/dev/null | head -1 || true))"

sed -e "s/\$(GN_VERSION)/$VERSION/" -e "s/\$(GN_BUILD)/$VERSION/" \
    scripts/packaging/Info.plist > "$APP_DIR/Contents/Info.plist"

# Ad hoc: there is no Developer ID. Nested code first, then the bundle, which
# seals Info.plist and the contents. Change nothing in the bundle after this.
codesign --force --sign - "$APP_DIR/Contents/MacOS/rclone" "$APP_DIR/Contents/MacOS/gn-drive"
codesign --force --sign - "$APP_DIR"
codesign --verify --deep --strict "$APP_DIR"

echo "✓ built $APP_DIR ($CONFIG, $VERSION)"
echo "  Run: open $APP_DIR"
