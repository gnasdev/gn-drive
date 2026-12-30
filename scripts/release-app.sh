#!/usr/bin/env bash
# Build GNDrive.app for a release and add it to that release's draft, next to
# the CLI files CI put there (.github/workflows/release-rust.yml). Run it on a
# Mac with Apple silicon that can read the private ns-gpui repository, so CI
# needs no key for it.
#
#   scripts/release-app.sh vX.Y.Z             build the zip into dist/release
#   scripts/release-app.sh vX.Y.Z --publish   also upload it and publish the draft
#   scripts/release-app.sh vX.Y.Z --publish --prerelease
#                                             publish it as a pre-release: the
#                                             latest release stays the one before,
#                                             so no installed app is told about it
#   scripts/release-app.sh vX.Y.Z --promote   make that pre-release the full,
#                                             latest release. Builds nothing.
#
# `--ref <commit>` builds another commit, to try the build. It never publishes.
# The window's tests run on that source first. Local edits are not built. A
# published release is never touched. The app is ad hoc signed, not notarised.
set -euo pipefail

die() { echo "release-app: $*" >&2; exit 1; }

tag="${1:-}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: release-app.sh vX.Y.Z [--publish [--prerelease] | --promote | --ref <commit>]"
shift
publish=0
prerelease=0
promote=0
ref=""
while [ $# -gt 0 ]; do
    case "$1" in
        --publish) publish=1 ;;
        --prerelease) prerelease=1 ;;
        --promote) promote=1 ;;
        --ref) ref="${2:?--ref needs a commit}"; shift ;;
        *) die "unknown argument: $1" ;;
    esac
    shift
done
[ "$publish" = 0 ] || [ -z "$ref" ] || die "--ref is for trying the build; it cannot publish"
[ "$prerelease" = 0 ] || [ "$publish" = 1 ] || die "--prerelease goes with --publish"
[ "$promote" = 0 ] || [ "$publish$ref" = 0 ] || die "--promote goes alone"

version="${tag#v}"
[[ "$version" != 0.[0-6].* ]] || die "0.6 and older are the Swift app"
slug=gnasdev/gn-drive

if [ "$promote" = 1 ]; then
    state="$(gh release view "$tag" -R "$slug" --json isDraft,isPrerelease --jq '"\(.isDraft) \(.isPrerelease)"')"
    [ "$state" = "false true" ] || die "$tag is not a published pre-release"
    gh release edit "$tag" -R "$slug" --prerelease=false --latest
    echo "==> $tag is now the latest release"
    exit 0
fi
[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] || die "needs a Mac with Apple silicon"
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
    [[ "$ref" =~ ^[0-9a-f]{40}$ ]] || die "the draft names no commit: $ref"
    # With a tag already there, publishing would take the tag's commit instead.
    [ -z "$(git -C "$root" ls-remote --tags origin "refs/tags/$tag")" ] || die "the tag $tag exists already"
    git -C "$root" fetch -q origin "$ref"
    # Publishing creates the tag. On a commit whose Swift release workflow still
    # answers to every version, it would replace these files with Swift ones.
    swift="$(git -C "$root" show "$ref:.github/workflows/release.yml" 2>/dev/null || true)"
    if [[ "$swift" == *'- "v*'* ]]; then
        die "this commit's .github/workflows/release.yml answers to $tag; make a draft from a newer one"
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
# CI cannot build the window (it needs the private ns-gpui crate), so this is
# where the released source is tested. A failure stops the release.
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$work/target}" \
    cargo test --locked --manifest-path "$work/src/apps/gn-drive-gpui/Cargo.toml"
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
# These files and no others, each with a checksum that matches.
want=""
for file in "$zip" "$cli" gn-drive-darwin-arm64.tar.gz; do
    want="$want$file"$'\n'"$file.sha256"$'\n'
    [ "$(awk '{print $2}' "$work/check/$file.sha256")" = "$file" ] || die "$file.sha256 is about another file"
    (cd "$work/check" && shasum -a 256 -c "$file.sha256") || die "$file does not match its checksum"
done
[ "$(ls "$work/check" | sort)" = "$(printf %s "$want" | sort)" ] || die "the draft holds other files than expected"
cmp "$out/$zip" "$work/check/$zip" || die "$zip is not the one built here"
if [ "$prerelease" = 1 ]; then
    gh release edit "$tag" -R "$slug" --draft=false --prerelease --latest=false
else
    gh release edit "$tag" -R "$slug" --draft=false --latest
fi
echo "==> published https://github.com/$slug/releases/tag/$tag"
