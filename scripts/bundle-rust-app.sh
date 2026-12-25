#!/usr/bin/env bash
# Build the Rust app bundle: the GPUI window, the gn-drive CLI and rclone.
#
#   scripts/bundle-rust-app.sh [version]
#
# Writes dist/rust/GNDrive.app, signed ad hoc. Publishes nothing. The window
# depends on the private ns-gpui repository, so cargo needs access to it.
# `CLI_ONLY=1` stops after the CLI and rclone, for a machine without access.
# CARGO_BUILD_TARGET builds for that target on a machine with another CPU.
set -euo pipefail

VERSION="${1:-dev}"
ROOT="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$ROOT"

export GN_DRIVE_VERSION="$VERSION"
export MACOSX_DEPLOYMENT_TARGET=14.0
TARGET="${CARGO_TARGET_DIR:-}"
TRIPLE="${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}"

# Panic messages carry source paths. Keep this machine's folders and user name
# out of a public download.
CARGO_DIR="${CARGO_HOME:-$HOME/.cargo}"
sep=$'\x1f'
CARGO_ENCODED_RUSTFLAGS="--remap-path-prefix=$HOME=/build${sep}--remap-path-prefix=$ROOT=/build/gn-drive"
CARGO_ENCODED_RUSTFLAGS+="${sep}--remap-path-prefix=$CARGO_DIR=/build/cargo"
for dir in "$CARGO_DIR"/git/checkouts/ns-gpui-*/*; do
    [ ! -d "$dir" ] || CARGO_ENCODED_RUSTFLAGS+="${sep}--remap-path-prefix=$dir=/build/ui"
done
export CARGO_ENCODED_RUSTFLAGS
no_local_paths() {
    local found
    found="$(LC_ALL=C grep -aoE "($HOME|$ROOT)/[[:graph:]]{0,90}" "$1" | sort -u | head -5 || true)"
    [ -z "$found" ] || {
        echo "✗ $(basename "$1") contains paths of this machine. A file it reads from there is missing on every other Mac:" >&2
        echo "$found" >&2
        exit 1
    }
}

RCLONE_SRC="${RCLONE_SRC:-$(command -v rclone || true)}"
if [ -z "$RCLONE_SRC" ] || [ ! -x "$RCLONE_SRC" ]; then
    echo "✗ rclone not found; install it or set RCLONE_SRC=/path/to/rclone" >&2
    exit 1
fi

cargo build --release --locked -p gn-drive-cli
CLI="${TARGET:-$ROOT/target}/${TRIPLE}release/gn-drive"

APP="$ROOT/dist/rust/GNDrive.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$CLI" "$APP/Contents/MacOS/gn-drive"
no_local_paths "$APP/Contents/MacOS/gn-drive"
# Follow a package manager's link: the bundle needs the file.
cp -L "$RCLONE_SRC" "$APP/Contents/MacOS/rclone"
chmod u+w "$APP/Contents/MacOS/rclone"

if [ "${CLI_ONLY:-}" = 1 ]; then
    echo "✓ $APP holds the CLI and rclone only (CLI_ONLY=1)"
    exit 0
fi

(cd apps/gn-drive-gpui && cargo build --release --locked)
WINDOW="${TARGET:-$ROOT/apps/gn-drive-gpui/target}/${TRIPLE}release/gn-drive-gpui"
cp "$WINDOW" "$APP/Contents/MacOS/GNDrive"
no_local_paths "$APP/Contents/MacOS/GNDrive"

# The icon, at every size macOS asks for.
ICONS="$(mktemp -d)/AppIcon.iconset"
mkdir -p "$ICONS"
SOURCE=apps/gn-drive-gpui/assets/app-icon.png
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$SOURCE" --out "$ICONS/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$SOURCE" --out "$ICONS/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONS" -o "$APP/Contents/Resources/AppIcon.icns"
rm -rf "$(dirname "$ICONS")"

sed "s/\$(GN_VERSION)/$VERSION/g" scripts/packaging/Info.rust.plist > "$APP/Contents/Info.plist"

# Ad hoc only: there is no signing identity.
codesign --force --sign - "$APP/Contents/MacOS/rclone" "$APP/Contents/MacOS/gn-drive"
codesign --force --sign - "$APP"
codesign --verify --deep --strict "$APP"

# A release build must not carry the dev control socket.
if grep -q "ns-dev-" "$APP/Contents/MacOS/GNDrive"; then
    echo "✗ the window was built with the dev control socket" >&2
    exit 1
fi

echo "✓ built $APP ($VERSION)"
# A binary for another CPU cannot run here.
if [ -z "$TRIPLE" ]; then
    "$APP/Contents/MacOS/gn-drive" --version
fi
du -sh "$APP"
