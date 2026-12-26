#!/usr/bin/env bash
# All formal checks: the TLA+ models, then the tests that hold the same rules
# on the real code. Needs Java 11+, cargo and rclone.
# GN_DRIVE_PROPTEST_CASES widens the random exploration (default here 200).
# GN_DRIVE_TLC_DEEP=1 also checks the larger *.deep.cfg bounds.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"

"$root/formal/run-specs.sh"
cd "$root"
export GN_DRIVE_PROPTEST_CASES="${GN_DRIVE_PROPTEST_CASES:-200}"
# --lib: the rules that need the crate's own parts. The names are the tests in
# formal/README.md.
cargo test --locked -p gn-drive-core --lib -- \
  safety_props record another_run a_kill_at_any_step \
  rclone::places:: runtime_hub:: progress_never board_engine:: \
  rclone::stats:: no_secret the_binary_is_at newer_is
cargo test --locked -p gn-drive-core --test auth_props --test cron_props --test order_props
