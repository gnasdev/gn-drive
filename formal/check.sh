#!/usr/bin/env bash
# All formal checks: the TLA+ models, then the tests that hold the same rules
# on the real code. Needs Java 11+, cargo and rclone.
# GN_DRIVE_PROPTEST_CASES widens the random exploration (default here 200).
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"

"$root/formal/run-specs.sh"
cd "$root"
export GN_DRIVE_PROPTEST_CASES="${GN_DRIVE_PROPTEST_CASES:-200}"
cargo test --locked -p gn-drive-core --lib -- safety_props record another_run a_kill_at_any_step
cargo test --locked -p gn-drive-core --test auth_props
