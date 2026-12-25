#!/usr/bin/env bash
# Build GNDrive.app for a release and add it to that release's draft, next to
# the CLI files CI put there (.github/workflows/release-rust.yml). Run it on a
# Mac with Apple silicon that can read the private ns-gpui repository, so CI
# needs no key for it.
#
#   scripts/release-app.sh vX.Y.Z             build the zip into dist/release
#   scripts/release-app.sh vX.Y.Z --publish   also upload it and publish the draft
#
# `--ref <commit>` builds another commit, to try the build. It never publishes.
# The source is exported from the commit, so local edits are not built. A
# published release is never touched. The app is ad hoc signed, not notarised.
set -euo pipefail

die() { echo "release-app: $*" >&2; exit 1; }

tag="${1:-}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: release-app.sh vX.Y.Z [--publish | --ref <commit>]"
shift
publish=0
ref=""
while [ $# -gt 0 ]; do
    case "$1" in
        --publish) publish=1 ;;
        --ref) ref="${2:?--ref needs a commit}"; shift ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done
[ "$publish" = 0 ] || [ -z "$ref" ] || die "--ref is for trying the build; it cannot publish"
[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] || die "needs a Mac with Apple silicon"

version="${tag#v}"
slug=gnasdev/gn-drive
root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/dist/release"
zip="GNDrive-$version-macos.zip"
cli="gn-drive-$version-macos-arm64.tar.gz"
work="$(mktemp -d "${TMPDIR:-/tmp}/release-app.XXXXXX")"
trap 'rm -rf "$work"' EXIT

is_draft() { [ "$(gh release view "$tag" -R "$slug" --json isDraft --jq .isDraft)" = true ]; }

rclone=""
if [ -z "$ref" ]; then
    is_draft || die "$tag is not a draft release; run the Release (Rust) workflow first"
    # A draft has no tag yet: build the commit CI built.
    ref="$(gh release view "$tag" -R "$slug" --json targetCommitish --jq .targetCommitish)"
    git -C "$root" fetch -q origin "$ref"
    ref=FETCH_HEAD
    # Publishing creates the tag. While the commit still has the Swift release
    # workflow, that tag would start it and replace these files with Swift ones.
    if [ "$publish" = 1 ] && git -C "$root" cat-file -e "$ref:.github/workflows/release.yml" 2>/dev/null; then
        die "retire .github/workflows/release.yml, then make a new draft; publishing would start it"
    fi
    # Ship the rclone that is in the CLI download.
    mkdir "$work/cli"
    gh release download "$tag" -R "$slug" -D "$work/cli" -p "$cli" -p "$cli.sha256"
    (cd "$work/cli" && shasum -a 256 -c "$cli.sha256")
    tar xzf "$work/cli/$cli" -C "$work/cli" rclone
    rclone="$work/cli/rclone"
fi

mkdir "$work/src"
git -C "$root" archive "$ref" | tar x -C "$work/src"
RCLONE_SRC="${rclone:-${RCLONE_SRC:-}}" CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}" \
    "$work/src/scripts/bundle-rust-app.sh" "$version"

mkdir -p "$out"
rm -f "$out/$zip" "$out/$zip.sha256"
ditto -c -k --sequesterRsrc --keepParent "$work/src/dist/rust/GNDrive.app" "$out/$zip"
"$root/scripts/verify-app-zip.sh" "$out/$zip"
(cd "$out" && shasum -a 256 "$zip" > "$zip.sha256")
echo "==> built $out/$zip"
[ "$publish" = 1 ] || exit 0

is_draft || die "$tag stopped being a draft; nothing uploaded"
gh release upload "$tag" -R "$slug" "$out/$zip" "$out/$zip.sha256" --clobber
# Publish only what downloads back as it was built.
mkdir "$work/check"
gh release download "$tag" -R "$slug" -D "$work/check"
(cd "$work/check" && for sum in *.sha256; do shasum -a 256 -c "$sum"; done)
[ -f "$work/check/$zip" ] || die "$zip is missing from the draft"
gh release edit "$tag" -R "$slug" --draft=false --latest
echo "==> published https://github.com/$slug/releases/tag/$tag"
