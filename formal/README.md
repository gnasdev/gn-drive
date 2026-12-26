# Formal checks

```bash
task formal                               # everything below (Java 11+, cargo, rclone), about 3 minutes
formal/run-specs.sh                       # TLA+ only, under a minute
GN_DRIVE_PROPTEST_CASES=2000 task formal  # wider random run
GN_DRIVE_TLC_DEEP=1 formal/run-specs.sh   # also the larger *.deep.cfg bounds
```

The `rust` job of `.github/workflows/ci.yml` runs `cargo test --workspace` (all the tests named
here, with fewer random cases) and `formal/run-specs.sh` when `crates/`, `apps/` or `formal/`
change. The window's own tests need the private `ns-gpui` crate: `scripts/hooks/pre-push` runs
them (`task hooks:install` turns it on).

Nothing here is proven. A TLA+ model says that the rules hold in the model, within its bounds; a
property test says that no counterexample turned up in the cases tried.

## Map

Every state machine, ordering rule, conservation rule, permission rule and calculation of the Rust
core, CLI and window. `core/` is `crates/gn-drive-core/src/`, `tests/` is
`crates/gn-drive-core/tests/`, `window/` is `apps/gn-drive-gpui/src/`. "Unit" means example tests
only: no model and no random exploration.

### Nothing is lost or deleted unasked

| Rule | Code | Checked by |
|---|---|---|
| A file cut short by a broken run is never copied over the whole one | `core/rclone/client.rs` `guarded`, `hold_back`; `rclone/recovery.rs` | `PairRuns`; `core/rclone/safety_props.rs` (real rclone, random trees); unit tests in `client.rs` |
| Folder overlap: same, inside, through links, accounts, capitals | `core/rclone/places.rs` `resolve`, `overlaps` | `places.rs` `overlap_is_what_the_disk_says_…` (against the real disk), unit tests |
| No two runs, in any process, that write what the other uses | `places.rs` `hold`, `try_hold` | `Holds`; `places.rs` `no_two_conflicting_runs_…` (threads, real locks) |
| A source without files never empties its target unasked; delete limit; preview changes nothing; same or nested sides and the whole disk refused | `client.rs` `refuse_empty_source`, `folders` | `tests/real_rclone_rpc.rs` (real rclone), unit |
| A schedule never confirms an empty source | `core/sync_engine.rs` `trigger_schedule`, `flow_engine.rs` `start_scheduled` | Unit (the confirmation is a parameter only the RPC calls set) |
| A save that fails halfway changes nothing | `core/store.rs` `save_flow`, `save_board_graph`; `database.rs` `transaction` | `tests/order_props.rs` |
| Every flag of a profile or step reaches rclone as saved | `flow_engine.rs` `profile_from_sync_config`, `sync_engine.rs` `profile_flags`, `client.rs` `build_args` | Unit. Not random: the test would repeat the table |

### Order

| Rule | Code | Checked by |
|---|---|---|
| Steps of a flow run in the order last chosen; add, delete, move, save, restart | `rpc/dispatcher.rs` `operations_*`, `flows_save`; `store.rs` | `tests/order_props.rs` |
| Board edges: each once, after the edges before it, never from a folder a failed edge left half filled | `core/board_engine.rs` `topo_layers`, `by_folder`, `run_board` | `board_engine.rs` `no_edge_runs_from_a_folder_…`, unit |
| History is newest first; counts match the rows; a killed run is closed, a live one is not | `store.rs` history methods | `tests/order_props.rs` |
| Next run time, five or six fields, names, `@every`, summer time | `core/cron.rs` `parse`, `next_after` | `tests/cron_props.rs` (minute-by-minute reference, two time zones), unit |
| Sleep or a changed clock: missed runs come once, no time runs twice | `cron.rs` `tick_at`, `add_at` | `tests/cron_props.rs` |
| What the app reports of a run is never older than its status | `core/runtime_hub.rs`, `flow_engine.rs` | `RuntimeView`; `runtime_hub.rs` `a_snapshot_is_never_older_…`, `what_happened_before_a_lock_…` |
| Progress events never push state changes out of a mailbox | `core/event_bus.rs` | `event_bus.rs` `progress_never_pushes_out_…` |

### State machines

| Machine | Code | Checked by |
|---|---|---|
| Password set, lock, unlock, quit, kill, change, remove; the two encrypted files | `core/auth.rs` | `ConfigLock`; `tests/auth_props.rs`; unit (`a_kill_at_any_step_…`) |
| Wrong-password delay and lockout | `auth.rs` `unlock` | `tests/auth_props.rs` counts attempts; unit. Attempts sent in parallel skip each other's delay (only a program on this computer can, and it can read the files) |
| Which methods answer while locked; lock refused during a run or sign-in | `rpc/dispatcher.rs` `handle`, `lock_blocker` | `tests/rpc_dispatcher.rs`. A board started at the same moment as a lock is not held back (boards are not in the window) |
| Window takes over from the background service and gives it back | `window/engine/core.rs`, `core/launchd.rs` | `Handover`; `core.rs` `the_window_pauses_…` (order), `launchd.rs` `the_exit_guard_runs_only_without_a_cancel` |
| One engine per settings folder | `core/instance_lock.rs` | Unit; the lock is the system's `flock` |
| Service install, start, confirm | `core/launchd.rs` | Unit with a fake `launchctl`. The real one would change this Mac |
| Sign-in: one at a time, cancel, never started by adding an account | `rpc/oauth.rs`, `rpc/handlers_remotes.rs` | Unit with a fake rclone. A real sign-in needs an account |
| Sync task: start, stop, busy, engine stop | `core/sync_engine.rs` | Unit, `tests/rpc_dispatcher.rs` |
| A scheduled flow does not hold the timer; a flow whose task is stopped from outside ends | `sync_engine.rs` `FlowExecutor`, `flow_engine.rs` `run_ops` | `sync_engine.rs` `a_scheduled_flow_does_not_hold_…`, `a_flow_ends_when_its_task_is_stopped_…` |
| File rows of a run: states only go forward, failures stay, at most 150 others | `core/rclone/stats.rs` `FileTransferTracker` | `stats.rs` `a_file_that_ended_never_goes_back_…` |
| Window: events and snapshots into what is drawn | `window/cache.rs`, `window/main.rs` | Unit in the window. No model: see Limits |

### Calculations, parsers, files

| What | Code | Checked by |
|---|---|---|
| Secrets hidden from messages, history and logs | `rpc/error.rs` `redact` | `error.rs` `no_secret_of_a_connection_string_…`, unit |
| rclone's progress lines and sizes | `rclone/stats.rs` | `a_line_of_any_text_is_read_without_a_panic`, unit |
| Update: newer version, checksum, program never missing from its path | `core/self_update.rs` | `self_update.rs` `newer_is_a_strict_order_…`, `the_binary_is_at_its_path_…`, unit with a fake server |
| Data of the Swift app opens with the same content | `crypto.rs`, `argon2id.rs`, `store.rs` | `tests/compat_fixtures.rs` |
| Canvas drawing ↔ flow steps | `window/graph.rs` | Unit (23 tests) |
| RPC parameter reading and JSON shapes, stdio framing | `rpc/params.rs`, `json.rs`, `stdio.rs` | Unit, `tests/rpc_dispatcher.rs`, `scripts/rpc-smoke.sh` |
| Paths, log ring, health file, keychain | `paths.rs`, `rpc/log_buffer.rs`, `health.rs`, `keychain.rs` | Unit. The real keychain test is `#[ignore]` |
| Screen text, sizes, colours | `window/*` | Not formal: `task uat:window` |

## TLA+ models (`specs/`)

Written by hand from the Rust code, not generated from it: a change to the modelled code has to be
carried into the model. Each `*.before-*.cfg` turns one rule off and TLC must find the
counterexample; `*.after.cfg` has all rules on and must hold.

| Model | Bounds | Rules a `before` config turns off |
|---|---|---|
| `PairRuns` | 2 runs, one direction, 2 kills | one run at a time on a pair; the record is written by rename and an empty one counts |
| `ConfigLock` | each rename and removal is one step | unlock removes the `.enc` first; lock writes every `.enc` before a plaintext goes |
| `Holds` | 2 runs (deep: 3), 3 folders, one read and one write each | looking and adding happen under the list lock; a dead run's entry does not count |
| `Handover` | one window, one service | a helper loads the service if the window dies; it starts before the service is stopped |
| `RuntimeView` | 3 runs of one flow with one step | a snapshot applies waiting events; it reads the status first; the hub takes events only under its lock; engines publish before they change status |

## Limits

- `Holds` does not model the folder comparison itself; the property test of `places.rs` does. A
  never-ending stream of new runs could overtake a waiting one.
- `Handover` takes `launchctl` calls as done when they return. A `kill -9` of the window during
  the very moment `launchctl bootout` runs could let the helper load the service before the stop
  lands. It does not model a person stopping the service from the window after it took over (it is
  started again at quit).
- Random tests of cron use whole minutes and a `*` month; seconds and months are example tests.
- The property tests use local folders, or a fake rclone. No cloud server, its clock or its partial
  uploads are involved.
- Neither a power loss nor a full disk is modelled.
- `window/cache.rs` (events into the drawn state) has example tests only. A model would have to
  follow the window's message loop, which changes with the screen; the engine side of the same
  events is `RuntimeView`.
- The Swift app is retired and not covered.
