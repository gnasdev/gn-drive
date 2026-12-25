# Formal checks

```bash
task formal                               # everything below (Java 11+, cargo, rclone)
formal/run-specs.sh                       # TLA+ only, a few seconds
GN_DRIVE_PROPTEST_CASES=2000 task formal  # wider random run
```

`cargo test --workspace` runs the same tests with 16 random cases each. The `rust` job in
`.github/workflows/ci.yml` runs it, and `formal/run-specs.sh`, when `crates/` or `formal/` change.

## TLA+ models (`specs/`)

Written by hand from the Rust code, not generated from it: a change to the modelled code has to be
carried into the model. Each `*.before-*.cfg` turns one rule off and TLC must find the
counterexample; `*.after.cfg` has all rules on and must hold.

| Model | Code | Invariant | Rules a `before` config turns off |
|---|---|---|---|
| `PairRuns` | `rclone/client.rs` `sync`, `guarded`; `rclone/recovery.rs` `Marker`; `rclone/places.rs` `hold` | a file cut short on the target is always on record | `before-overlap`: one run at a time between the same folders. `before-empty`: the record is written by rename, and an empty one counts |
| `ConfigLock` | `auth.rs` `decrypt_config_files`, `encrypt_config_files`, `recover_from_crash` | the newest content of `rclone.conf` and the database stays in a file the next start keeps | `before-stale-enc`: unlock removes the `.enc` before the app writes. `before-remove-first`: lock writes every `.enc` before a plaintext file goes |

## Tests tied to the real code

| Test | Rule |
|---|---|
| `rclone/client.rs` `a_second_run_does_not_remove_the_record_of_one_still_going`, `a_run_waits_for_every_run_that_writes_a_folder_it_uses`, `stop_works_while_waiting_for_another_run_of_the_same_folders`, `a_push_repairs_after_a_record_that_a_crash_left_empty` | `PairRuns` |
| `rclone/safety_props.rs` (real rclone, local folders) | random trees left by a broken push, with names that look like filter patterns: a pull harms no local file, the next push completes every cut file, a re-sync keeps every complete file |
| `tests/auth_props.rs` | random writes, setup, unlock, lock, quit, kill, change and remove: no file is lost, a clean lock leaves no plaintext |
| `auth.rs` `a_kill_at_any_step_of_lock_or_unlock_keeps_both_files` and the tests around it | `ConfigLock`, at each file step |

## Limits

- `PairRuns` covers two runs over the same two paths. Which other runs are held back (a parent and
  its sub-folder, three places in a chain, links) is checked by the tests in `rclone/places.rs` and by
  `a_run_waits_for_every_run_that_writes_a_folder_it_uses`, not by the model.
- `PairRuns` models two runs of one direction and at most two kills. It does not model the content
  checks that decide whether a short file is a cut copy; the property tests do.
- The property tests use local folders behind an `alias` remote. No real cloud server, its clock or
  its partial uploads are involved.
- `ConfigLock` treats each rename and removal as one step and does not model a power loss, or two
  processes (`auth.rs` takes a folder lock for those).
- Not modelled: the cron scheduler, flow and board order, the SQLite store, self-update, the Swift app.
