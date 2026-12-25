#!/usr/bin/env bash
# Download the official rclone for one CPU into <dir> and print the binary's
# path. For the Intel CI machines: Homebrew builds rclone from source there,
# and gives no arm64 one to bundle.
#
#   scripts/ci-rclone.sh arm64|amd64 <dir>
set -euo pipefail

VERSION=1.76.1
ARCH="${1:?usage: ci-rclone.sh arm64|amd64 <dir>}"
DIR="${2:?usage: ci-rclone.sh arm64|amd64 <dir>}"
# From https://downloads.rclone.org/v$VERSION/SHA256SUMS
case "$ARCH" in
arm64) SUM=f8a11796fca19cf93e8f2ea9975c63ce976b48975af3f3ccf734441479eac292 ;;
amd64) SUM=e87e6578a46f1f4fc6c47f06cc998b738c6ef4499ead8409f1a85fef63386213 ;;
*) echo "✗ unknown CPU $ARCH" >&2 && exit 1 ;;
esac

NAME="rclone-v$VERSION-osx-$ARCH"
mkdir -p "$DIR"
curl -fsSL --retry 3 -o "$DIR/$NAME.zip" "https://downloads.rclone.org/v$VERSION/$NAME.zip"
echo "$SUM  $DIR/$NAME.zip" | shasum -a 256 -c - >&2
unzip -qo "$DIR/$NAME.zip" "$NAME/rclone" -d "$DIR"
echo "$DIR/$NAME/rclone"
