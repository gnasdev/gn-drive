#!/usr/bin/env bash
# Put an arm64 rclone in <dir> and print its path, for a CI machine whose own
# `brew install rclone` is x86_64. It is Homebrew's arm64 bottle, so brew
# checks its checksum.
#
#   scripts/ci-arm64-rclone.sh <dir>
set -euo pipefail

DIR="${1:?usage: ci-arm64-rclone.sh <dir>}"
mkdir -p "$DIR"
brew fetch --bottle-tag=arm64_tahoe rclone >&2
tar -xzf "$(brew --cache --bottle-tag=arm64_tahoe rclone)" -C "$DIR"
BIN="$(find "$DIR" -type f -path '*/bin/rclone' | head -1)"
test "$(lipo -archs "$BIN")" = arm64
echo "$BIN"
