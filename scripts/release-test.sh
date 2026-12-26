#!/usr/bin/env bash
# `release.sh --check` against a fake GitHub: it can be run again after the
# release workflow was cancelled, and still refuses a real failed check.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/bin"

cat >"$tmp/bin/gh" <<'FAKE'
#!/usr/bin/env bash
filter=""
while [ $# -gt 0 ]; do
    case "$1" in
        */check-runs) checks=1 ;;
        --jq) filter="$2"; shift ;;
    esac
    shift
done
[ -z "${checks:-}" ] || jq -r "$filter" "$CHECKS"
FAKE
cat >"$tmp/bin/git" <<'FAKE'
#!/usr/bin/env bash
case "$1 ${2:-}" in
    "rev-parse FETCH_HEAD") echo abc ;;
    "show abc:docs/releases/9.9.9.md") echo notes ;;
    "show abc:CHANGELOG.md") echo '## [v9.9.9]' ;;
esac
FAKE
cat >"$tmp/bin/uname" <<'FAKE'
#!/usr/bin/env bash
[ "$1" = -s ] && echo Darwin || echo arm64
FAKE
printf '#!/bin/sh\n' >"$tmp/bin/cargo"
printf '#!/bin/sh\necho h\necho "x 0 0 99"\n' >"$tmp/bin/df"
chmod +x "$tmp/bin"/*

run() {
    printf '{"check_runs":[{"name":"CI","conclusion":"success"},{"name":"%s","conclusion":"%s"}]}' "$1" "$2" >"$tmp/checks.json"
    CHECKS="$tmp/checks.json" PATH="$tmp/bin:$PATH" "$root/scripts/release.sh" v9.9.9 --check >"$tmp/out" 2>&1
}

run "Build GNDrive.app + CLI (Rust)" cancelled || { cat "$tmp/out"; echo "FAIL: a cancelled release run blocks the next one"; exit 1; }
if run "Rust test and app bundle" failure; then
    echo "FAIL: a failed check was accepted"
    exit 1
fi
echo "release.sh checks: ok"
