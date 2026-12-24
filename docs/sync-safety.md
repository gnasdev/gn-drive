# Sync safety defaults (Rust engine)

The Rust engine only. The Swift app is unchanged.

## What changes for existing flows and profiles

Nothing has to be edited. A value set on a profile still wins over a default.

| Case | Before | Now |
|---|---|---|
| Push or pull after a run that failed, was stopped, was killed, or logged errors | A file cut short on the target is newer than its source, so `--update` skips it forever and the run says "completed" | Both sides are listed once; files that are shorter on the target **and** were written there since that run started (10 min of clock slack) are sent again |
| Push or pull that finished cleanly | `--update` | The same, no extra listing |
| Copy or move with "update" or "ignore existing" | Same gap | Same repair |
| Two-way sync | A lock left by a killed run blocks the flow until the file is deleted | `--recover --resilient --max-lock 2m`; a lock whose process is gone is removed and the run starts at once |
| Lost or stalled network | Can go on for hours (rclone nests its retries) until Stop | Stopped after 5 min with no bytes, checks, listings or deletes, with that reason |
| Timeouts | rclone's 1 min connect, 5 min idle | 30 s connect, 2 min idle |
| History error text | The whole rclone command and the start of its output | rclone's reason when it gave one |

## Limits

- A file truncated **before** this version has no record and is not repaired. A `check` run finds it.
- The repair overwrites a target file only if it is shorter than the source and newer than the start of the unclean run. An edit made on the target inside that window that also shrinks the file is overwritten.
- Two-way sync has no repair pass: rclone's recovery handles interrupted runs. It was tested with local folders (`.partial` files), not with a server that keeps half uploads. No `--conflict-resolve` is set, so a conflict keeps both copies.
- A legitimate step that shows no progress for 5 minutes (for example hashing one very large local file) would be stopped. `GN_DRIVE_STALL_SECS` changes the limit.
- A small record per push or pull lives in `<config>/unfinished/` while a run is not known to be clean. It holds a time; its name is a hash.

## The window and the background service

Only one of them can own the engine. When the service holds it, the window offers **Stop service and open**: it unloads the launchd job, opens, and loads it again on quit. A run in progress in the service is cancelled. If the window is killed, the service starts again at the next login. `gn-drive service start` now also works after `gn-drive service stop`.
