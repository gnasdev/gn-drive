#!/usr/bin/env bash
# Which CI jobs a change needs. Reads changed paths, one per line, and prints
# `swift=true|false` and `rust=true|false`.
#
#   git diff --name-only --no-renames BASE...HEAD | scripts/ci-changes.sh
#
# Documentation alone needs neither. A path not listed here needs both.
set -euo pipefail

swift=false
rust=false
seen=false
while IFS= read -r path; do
    [ -n "$path" ] || continue
    seen=true
    case "$path" in
        # The Go and Vue trees are reference only.
        *.md | docs/* | cmd/* | internal/* | frontend/* | go.mod | go.sum) ;;
        Sources/* | Tests/* | Package.swift | Package.resolved) swift=true ;;
        scripts/bundle-app.sh | scripts/dev-swift.sh | scripts/packaging/Info.plist) swift=true ;;
        .github/workflows/release.yml) swift=true ;;
        crates/* | apps/* | formal/* | Cargo.toml | Cargo.lock) rust=true ;;
        scripts/bundle-rust-app.sh | scripts/packaging/Info.rust.plist) rust=true ;;
        scripts/ci-ns-gpui-access.sh | scripts/rpc-smoke.sh | scripts/release-app.sh | scripts/release.sh) rust=true ;;
        .github/workflows/release-rust.yml) rust=true ;;
        *) swift=true rust=true ;;
    esac
done
# No list at all means the difference is not known.
[ "$seen" = true ] || swift=true rust=true
printf 'swift=%s\nrust=%s\n' "$swift" "$rust"
