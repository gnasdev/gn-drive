#!/usr/bin/env bash
# Release the newest commit on main as a pre-release, with one command.
#
#   scripts/release.sh vX.Y.Z --check   only look whether it could be released
#   scripts/release.sh vX.Y.Z           build and publish the pre-release
#
# Needs a Mac with Apple silicon that can read ns-gpui, and `gh` signed in.
# Nobody is told about a pre-release; `release-app.sh vX.Y.Z --promote` makes
# it the latest release later. See docs/packaging-rust.md.
set -euo pipefail

die() { echo "release: $*" >&2; exit 1; }

tag="${1:-}"
[[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "usage: release.sh vX.Y.Z [--check]"
check=0
case "${2:-}" in
    "") ;;
    --check) check=1 ;;
    *) die "unknown argument: $2" ;;
esac
version="${tag#v}"
slug=gnasdev/gn-drive
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

echo "==> looking at main"
[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] || die "needs a Mac with Apple silicon"
[[ "$version" != 0.[0-6].* ]] || die "0.6 and older are the Swift app"
git fetch -q origin main
commit="$(git rev-parse FETCH_HEAD)"
[ -n "$(git show "$commit:docs/releases/$version.md" 2>/dev/null)" ] \
    || die "docs/releases/$version.md is not on main"
[ "$(git show "$commit:CHANGELOG.md" | sed -n 's/^## \[\(v[^]]*\)\].*/\1/p' | head -1)" = "$tag" ] \
    || die "$tag is not the first entry in CHANGELOG.md on main"
releases="$(gh api --paginate "repos/$slug/releases" --jq '.[].tag_name')"
! grep -qxF "$tag" <<<"$releases" || die "$tag has a release or a draft already"
[ -z "$(git ls-remote --tags origin "refs/tags/$tag")" ] || die "the tag $tag exists already"

# The release workflow's own job says nothing about the commit: one that was
# cancelled for want of a runner must not block the next try.
checks="$(gh api --paginate "repos/$slug/commits/$commit/check-runs" \
    --jq '.check_runs[] | select(.name != "Build GNDrive.app + CLI (Rust)") | "\(.conclusion // .status) \(.name)"')"
[ -n "$checks" ] || die "no checks ran on $commit"
bad="$(grep -v '^\(success\|skipped\|neutral\) ' <<<"$checks" || true)"
[ -z "$bad" ] || die "not every check on $commit passed:"$'\n'"$bad"
grep -q '^success ' <<<"$checks" || die "every check on $commit was skipped"

cargo metadata --locked --format-version 1 \
    --manifest-path apps/gn-drive-gpui/Cargo.toml >/dev/null \
    || die "this Mac cannot get the window's sources (ns-gpui)"
free="$(df -g "$root" | awk 'NR==2 {print $4}')"
[ "$free" -ge 8 ] || die "only $free GB free; the build needs about 8"
echo "==> $tag can be released from $commit"
[ "$check" = 0 ] || exit 0

# The run this command starts is the newest one that was not there before.
runs() {
    gh run list -R "$slug" -w release-rust.yml -e workflow_dispatch -c "$commit" -L 20 \
        --json databaseId --jq '.[].databaseId'
}
before="$(runs)"
gh workflow run release-rust.yml -R "$slug" --ref main -f version="$version"
run=""
for _ in $(seq 24); do
    sleep 5
    run="$(runs | grep -vxF "${before:-none}" | head -1 || true)"
    [ -z "$run" ] || break
done
[ -n "$run" ] || die "the workflow did not start on $commit (did main move?); look at https://github.com/$slug/actions"

echo "==> waiting for https://github.com/$slug/actions/runs/$run"
state=""
for _ in $(seq 180); do
    state="$(gh run view "$run" -R "$slug" --json status,conclusion \
        --jq 'if .status == "completed" then .conclusion else "" end' || true)"
    [ -z "$state" ] || break
    sleep 30
done
[ "$state" = success ] || die "the workflow ended with: ${state:-no result after 90 minutes}. Nothing is published."

echo "==> building the app. If this stops: scripts/release-app.sh $tag --publish --prerelease"
exec scripts/release-app.sh "$tag" --publish --prerelease
