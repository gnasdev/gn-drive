#!/bin/sh
# Line and branch coverage of the real test suites, with a floor under each.
# Needs cargo-llvm-cov and a rustup toolchain with llvm-tools-preview (Homebrew's
# Rust has no llvm-tools: PATH="$HOME/.cargo/bin:$PATH" puts rustup first).
#
#   scripts/coverage.sh engine   gn-drive-core + gn-drive-cli
#   scripts/coverage.sh window   apps/gn-drive-gpui (needs the ns-gpui repository)
#   scripts/coverage.sh          both
#
# The counts include the `#[cfg(test)]` code that lives beside the sources.
set -eu
cd "$(dirname "$0")/.."

measure() {
  name=$1 lines=$2 branches=$3
  shift 3
  mkdir -p target
  report="$PWD/target/coverage-$name.json"
  # Branch coverage is an unstable compiler flag.
  RUSTC_BOOTSTRAP=1 cargo llvm-cov clean "$@" >/dev/null 2>&1 || true
  RUSTC_BOOTSTRAP=1 cargo llvm-cov --branch --locked "$@" --no-report
  if [ "$name" = window ]; then
    RUSTC_BOOTSTRAP=1 cargo llvm-cov report --branch --manifest-path "$2" \
      --json --summary-only --output-path "$report"
  else
    RUSTC_BOOTSTRAP=1 cargo llvm-cov report --branch --json --summary-only --output-path "$report"
  fi
  python3 -I - "$name" "$report" "$lines" "$branches" <<'PY'
import json, sys
name, report, line_floor, branch_floor = sys.argv[1:]
covered = {"lines": [0, 0], "branches": [0, 0]}
for f in json.load(open(report))["data"][0]["files"]:
    # The window build also instruments gn-drive-core; that has its own floor.
    if name == "window" and "/apps/gn-drive-gpui/" not in f["filename"]:
        continue
    for kind, total in covered.items():
        total[0] += f["summary"][kind]["covered"]
        total[1] += f["summary"][kind]["count"]
failed = False
for kind, floor in (("lines", float(line_floor)), ("branches", float(branch_floor))):
    hit, count = covered[kind]
    share = 100 * hit / count if count else 100.0
    print(f"{name} {kind}: {share:.1f}% of {count} (floor {floor}%)")
    failed |= share < floor
sys.exit(1 if failed else 0)
PY
}

which=${1:-all}
case "$which" in
  engine | all) measure engine 94 79 --workspace ;;
esac
case "$which" in
  window | all) measure window 79 60 --manifest-path apps/gn-drive-gpui/Cargo.toml ;;
esac
