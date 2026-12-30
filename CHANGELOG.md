# Changelog

All notable changes to GN Drive will be documented in this file.

## Unreleased

## [v0.7.5] - 2026-12-30

For users: [docs/releases/0.7.5.md](docs/releases/0.7.5.md).

- **Security:** Apply update and `gn-drive self-update` install only release files signed with a pinned ed25519 key kept outside GitHub.
- A very large `@every` interval is refused. Saved, it stopped the engine from starting.
- A service installed with `GN_DRIVE_CONFIG_DIR` now runs against that folder, and `&` or `<` in a path no longer breaks its launchd file.
- `service status` shows the last sync, the next schedule, the running tasks and the last error.
- A long-running service no longer keeps a thread and a result for every run it has done.
- Locking the app ends the rclone commands still reading the config before it is encrypted. Account tests, quota and browsing give up after 20 s instead of hanging, and Stop and Lock work while they wait. The pending-files listing ends with its sync.
- Ctrl+C or SIGTERM during `gn-drive sync`, `board`, `profile` or `remote` stops rclone and leaves the settings encrypted.
- Quitting while a sign-in waits also ends `rclone authorize`, so the next sign-in finds its port free.
- **Security:** `auth.json` held the encryption key itself (as the password hash), so a copy of the settings folder opened the encrypted files without the master password. The key is now separate, and existing folders are converted the next time they are opened. A copy made before that still holds the old key: sign your cloud accounts in again if such a copy may have leaked. Older versions cannot open a converted folder; remove the master password before going back to one.
- The window works on your other machines. Pick one at the top of the flow list to edit, run and stop its flows through your own SSH setup and the `gn-drive` installed on it. Nothing is installed, no port is opened, and an unknown host key is refused. This Mac's own syncs keep running.

## [v0.7.4] - 2026-12-28

For users: [docs/releases/0.7.4.md](docs/releases/0.7.4.md).

- In the macOS app, Apply update now downloads, verifies and swaps the whole `GNDrive.app` bundle instead of answering "unsupported"; quit and reopen GN Drive to use the new version.
- `gn-drive self-update` inside the app bundle updates the app the same way.
- People on 0.7.3 or older must download 0.7.4 by hand once, because those builds do not contain the fix.

## [v0.7.3] - 2026-12-28

For users: [docs/releases/0.7.3.md](docs/releases/0.7.3.md).

- In the window, the Logs tab no longer builds the clipboard text on every frame; it does so only when Copy is clicked, keeping the window lighter while logs are shown.

## [v0.7.2] - 2026-12-27

For users: [docs/releases/0.7.2.md](docs/releases/0.7.2.md).

- A schedule now runs through the repeated hour when the clocks go back, and saving a flow no longer restarts its `@every` interval.
- A flow stopped with `sync.stop` or when the engine stops no longer stays running; a scheduled flow no longer holds the timer and delays other schedules or quit.
- A run that ended no longer shows the previous run's error, and a burst of progress lines no longer drops the step that ended.
- A status snapshot can no longer miss an error that was already published.
- A kill during `gn-drive self-update` no longer leaves no program at its path.
- A board no longer runs an edge on a folder that another edge is still filling.
- A connection string's `password2`, `key_pem` or `key=` is hidden in history, logs and errors.
- `gn-drive doctor` reports a locked app instead of failing.
- In the window, discarding typed text when switching flows now switches the flow, Find puts the cursor in its field, and history times show each run's own clock offset instead of today's.
- **Changed:** the window's icons now come from Lucide.

## [v0.7.1] - 2026-12-26

For users: [docs/releases/0.7.1.md](docs/releases/0.7.1.md). What a run refuses and why: [docs/sync-safety.md](docs/sync-safety.md).

- A push or pull whose source is empty or missing no longer empties the target. The window asks and can run it once; the command line has `--allow-empty-source`; a schedule never confirms.
- A folder that is not chosen, is the whole disk, or is not a whole path is refused, also through a link or an account name. So are two folders that are the same or one inside the other when a link hides it: that deleted the source.
- A run waits while another run writes a folder it uses, also a parent, a sub-folder or a link to it. The record of an unfinished run is written in one step, and one a crash left empty still counts.
- An unknown action in a schedule or a board is refused instead of run as a push. Board edges use their own settings, and an edge whose source was not filled is skipped.
- A profile's filter file is used, and `profiles.save` keeps the delete limit and five other options. A delete limit never loosens a two-way sync.
- `gn-drive sync pull --dry-run` previews the pull; it showed a push.
- Two folders that share an id on the canvas keep their own connections when the flow is saved.
- Deleted files are shown as deleted, a preview says what it would do, finished runs show no waiting files, and Stop reports the end only once rclone has stopped.
- A new colour palette (Radix).

## [v0.7.0] - 2026-12-25 (pre-release)

The Rust app replaces the Swift app. For users: [docs/releases/0.7.0.md](docs/releases/0.7.0.md).

- Sync safety: files cut short are sent again, stale two-way locks and stalled runs are handled, a file edited during a broken run is kept twice, and encrypted data is kept when `auth.json` is damaged. See [docs/sync-safety.md](docs/sync-safety.md).
- A new window, available in Vietnamese, with a search and plain field names in Add cloud account, and a first master password from Settings.
- Packaging for the Rust app, and a notice when a newer version exists. See [docs/packaging-rust.md](docs/packaging-rust.md).

## [v0.6.2] - 2026-12-25

Swift release. [docs/releases/0.6.2.md](docs/releases/0.6.2.md).

- `GNDrive.app` is signed as a whole bundle (ad hoc), so its signature verifies. 0.6.0 and 0.6.1 did not. CI and the release check the zipped app.

## [v0.6.1] - 2026-12-24

Swift release. Who is affected and what to do: [docs/releases/0.6.1.md](docs/releases/0.6.1.md).

- Changing the master password no longer deletes the open database (lost flows and history).
- A password set with an empty `rclone.conf` no longer locks the folder; folders already locked this way open again.
- A wrong password in "Remove password" no longer closes the data until the next start, and locking keeps recent writes while another process has the database open.
- Runs left "running" by a killed process are marked failed at the next start.
- `self-update` finds the published asset names, and releases also publish `gn-drive-darwin-arm64.tar.gz` for 0.6.0. It updates the command-line tool only, not the app.

## [v0.6.0] - 2026-10-24

- Rust engine + CLI workspace (`gn-drive-core`, `gn-drive-cli`) with an NDJSON RPC dispatcher, used in-process by the GPUI window in ns-gpui.
- Swift: `gn-drive serve` RPC command for GPUI parity.
- `remote add` refuses OAuth remote types so the CLI never starts an interactive sign-in.
- Release pipeline fixed: the Swift CLI entry point no longer lives in `main.swift` (`@main` was rejected by CI's compiler).

## [v1.0.0] - 2026-06-09

### Major: Web stack GA — Wails deprecated

- **Single-process CLI + Vue 3 web UI** is the only supported runtime. The Wails v3 desktop app (Angular 21) has been removed.
- One binary, one process, one port. Sync engine, HTTP API, and Vue SPA share the process. No IPC, no JSON-RPC, no separate daemon.
- Loopback-only binding (`127.0.0.1`) on static port **53241** (IANA dynamic range; override with `--port`). CORS restricted to `localhost` and `127.0.0.1`.
- 10 CLI subcommands: `run`, `service`, `sync`, `board`, `profile`, `remote`, `self-update`, `version`, `doctor`, `completion`.
- HTTP API at `/api/v1` (45+ endpoints) with chi router + SSE event stream.
- 11 Vue 3 routes: Unlock, Dashboard, Profiles, Remotes, Operations, Boards, Flows, Schedules, History, Service, Settings.
- Service mode (opt-in): `gn-drive service install` registers with systemd (Linux) / launchd (macOS) / SCM (Windows). `service.health` heartbeat file written every 5s.
- Cross-platform: Linux, macOS, Windows. Builds produce a single `~12MB` binary with embedded frontend.

### Migration from v0.3.x

- Existing `~/.config/gn-drive/` data is loadable without migration: `auth.json`, `rclone.conf`, `gn-drive.db` schema are unchanged.
- Just install the new binary: `go install github.com/gnasdev/gn-drive/cmd/gn-drive@latest` and run `gn-drive run`.
- If you had the Wails desktop app installed, uninstall it manually (the binary is no longer built).

### Developer migration

- `go.mod` is at the root (was at `desktop/`). Run `go build ./cmd/gn-drive`.
- Frontend in `frontend/` (was at `desktop/frontend/`). Run `pnpm install` then `task build:fe` (or `task build` for the full pipeline).
- See `docs/specs/planning/refactor-gn-drive-web-stack.md` for the full plan and rationale.

## [v0.4.0-alpha] - 2026-06-09

### Refactor

- **Web stack alpha** — Single-process CLI + Vue 3 frontend (Phase 1+2 of `docs/specs/planning/refactor-gn-drive-web-stack.md`).
  - New `cmd/gn-drive/` CLI with `cobra` (10 subcommands: run, service, sync, board, profile, remote, self-update, version, doctor, completion).
  - `internal/{config, ports, instance, eventbus, logging, auth, store, rclone, syncengine, app}` packages with constructor-based dependency injection (no package-level singletons).
  - SQLite store with 7 repositories (settings, profile, schedule, history, board, flow, delta) and 47-column profile schema (matches Wails format for cross-compat).
  - Argon2id + AES-256-GCM auth with rate limit, crash recovery, and `--unlock-stdin` for service mode.
  - rclone shell-out wrapper (`exec.Command("rclone", ...)`) — no rclone Go library dependency.
- **Cleanup** — Removed orphaned Wails build artifacts (`gn-drive`, `gn-drive.app/`, `scripts/build-macos.sh`, `desktop/frontend/`, `desktop/Taskfile.yml`, empty `internal/config/config.go` placeholder). Updated `README.md` and `.gitignore` to reflect the web stack. Legacy Wails desktop app retained in `desktop/` until Phase 7.

## [v0.3.0] - 2026-02-12

### Features

- **Zoneless Angular** — Removed zone.js and enabled Angular's `provideZonelessChangeDetection()`. All `NgZone.run()` calls eliminated, `detectChanges()` replaced with `markForCheck()` for idiomatic zoneless change detection. Canvas drag handlers retain `detectChanges()` for synchronous visual feedback.
- **Solarized Light theme** — Applied Solarized Light color scheme globally via CSS custom properties. Operation settings panel redesigned into card-based sections with colored headers using the Solarized palette.
- **Operation settings UI redesign** — Reorganized settings panel into collapsible card sections. Advanced settings collapsed by default for a cleaner initial view.
- **Flow delete confirmation** — Added confirmation dialog when deleting a non-empty flow to prevent accidental data loss.
- **Delta detection service** — Added backend delta detection service (`desktop/backend/delta/`) for change-based sync optimization with file watching and state persistence.
- **Check-phase progress display** — Added `TotalChecks` streaming from rclone and progress bar now shows check progress (`checks/totalChecks`) during the check-only phase.
- **Cache clearing before sync** — `ClearFsCache()` and `ClearStatsCache()` are now called before each flow edge execution for clean state.

### Improvements

- **Sync status UX** — Refactored sync-status and operation-logs-panel components to Angular signals (`input`/`computed`). Progress bar is green, syncing files yellow, status icons white.
- **Error/checks count accuracy** — Fixed error/checks count mismatch by deriving counts directly from the transfer list instead of separate counters.
- **Error file prioritization** — Error files are now prioritized in the transfer list (shown after syncing, before completed).
- **FastList always-on** — Removed FastList from user-configurable settings; now always enabled globally via `UseListR = true` for reduced API calls.
- **Reduced default window height** — Default window height reduced to 600px for better fit on smaller screens.

### Documentation

- Updated SECURITY.md — Fixed `LockoutStatus` fields, `auth.json` example, event routing.
- Updated API.md — Fixed `ExportOptions`/`ImportOptions`, added `FlowService`, updated all model structs.
- Updated ARCHITECTURE.md — Updated service count to 17, added 2-phase init, SQLite storage details.
- Updated EVENTS.md — Added `SyncProgressData`, Operation/Crypt events, fixed event routing.

---

## [v0.2.0] - 2026-02-10

### Features

- **Master password protection** — Added optional master password that encrypts `rclone.conf` and `gn-drive.db` at rest using AES-256-GCM with Argon2id key derivation. Includes lock/unlock lifecycle, rate limiting with exponential backoff, crash recovery, and encrypted export/import support.

### Fixes

- **TypeScript type mismatches** — Fixed `ExportOptions.encrypt_password` optional vs required, `ImportPreview` nullable fields, and null guard on `ValidateImportFileWithPassword` return.

### Documentation

- Added macOS Gatekeeper bypass instructions to README.

---

## [v0.1.0] - 2026-02-09

### Features

- **CI/CD pipeline** — GitHub Actions workflow for automated builds on Linux and macOS (ARM64).
- **Provider icons** — Added cloud provider icons in the remote management UI.
- **Path browser "." option** — Added current directory option in path browser for convenience.
- **Native macOS notifications** — Replaced `beeep` library with native macOS notifications via `UNUserNotificationCenter`.
- **Channel-driven sync status** — Replaced polling-based sync status with channel-driven structured DTOs for real-time progress updates.
- **Per-task rclone concurrency isolation** — Each sync task gets isolated config (`fs.AddConfig`), stats (`accounting.WithStatsGroup`), and filter context to prevent cross-task interference.
- **SyncConfig profile for operations** — Operations now use `SyncConfig Profile` (JSON column) instead of flat SQL columns with automatic DB migration.
- **Flows (replacing operations)** — Replaced operations tree with flows system, added DB service for persistence.
- **NeoBrutalism UI** — Reworked UI with NeoBrutalism-inspired operations tree interface.
- **Log service** — Added log buffer and log service for reliable log delivery with sequence numbers.
- **Import/Export** — Configuration backup (profiles, remotes, boards) with optional token inclusion and merge/replace restore modes.
- **System tray** — System tray integration with quick board execution.
- **Start at login** — Option to launch GN Drive automatically at system startup.
- **Desktop notifications** — Notifications for sync completion and failure events.
- **Board system** — Visual workflow orchestration with DAG execution, magnet highlight, and edge reconnection.
- **Profile editor** — Profile creation and editing dialog with validation.
- **Sidebar navigation** — Dashboard, file browser, history, schedules, and settings components.
- **macOS app bundle** — Enhanced macOS build process with app bundle creation and code signing.

### Fixes

- Fixed sync status display retention after flow execution completes.
- Fixed CI/CD: pinned wails3 version, reordered Linux deps, fixed Go cache path, recreated wailsjs symlink after bindings generation.
- Removed darwin/amd64 build target (macos-13 runner deprecated).
- Fixed tray menu functionality.
