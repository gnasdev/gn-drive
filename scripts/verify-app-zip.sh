#!/usr/bin/env bash
# Unzip a packaged GNDrive.app zip and check its code signature. Fails on a
# bundle that was not signed as a whole, or changed after it was signed.
#
#   scripts/verify-app-zip.sh GNDrive-<version>-macos.zip
set -euo pipefail

ZIP="${1:?usage: verify-app-zip.sh GNDrive-<version>-macos.zip}"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/verify-app.XXXXXX")"
trap 'rm -rf "$TMP"' EXIT

ditto -x -k "$ZIP" "$TMP"
codesign --verify --deep --strict --verbose=2 "$TMP/GNDrive.app"
