# GN Drive

Local-only sync engine and macOS app for cloud storage, powered by [rclone](https://rclone.org/). Google Drive, Dropbox, OneDrive, iCloud Drive, Yandex Disk, Google Photos and any other rclone provider.

## State of the code

| Part | Status |
|---|---|
| Engine and CLI: `crates/gn-drive-core`, `crates/gn-drive-cli` | Current (Rust) |
| Window: `apps/gn-drive-gpui` | Current (GPUI), links the engine in-process |
| Swift: `Sources/`, `Tests/`, `Package.swift` | Old. Releases up to v0.6.2 were built from it; kept until the owner removes it |
| Go: `cmd/`, `internal/`; Vue portal: `frontend/` | Reference only |

The Rust engine has no HTTP server and no web UI.

## Features

- **Flows and operations**: sequential work units (source → target + action) with optional cron
- **Sync profiles**: named option bags for CLI one-shot sync (`push`, `pull`, `bi`, `bi-resync`, `dry-run`)
- **Remotes**: list, add, test and delete rclone remotes
- **Boards**: DAG of nodes and edges, CLI `gn-drive board` only (legacy; prefer flows)
- **Master password**: Argon2id + AES-256-GCM encrypts `rclone.conf` and the SQLite database at rest
- **Background service**: opt-in, launchd
- **Self-update**: Apply update in the app, or `gn-drive self-update`
- **MCP server**: `gn-drive mcp` gives AI agents the same features, with confirmation for anything destructive ([docs/mcp.md](./docs/mcp.md))

## Install the latest release

macOS on Apple silicon. Releases from v0.7.0 are the Rust app. It is not notarized.

- App: download `GNDrive-<version>-macos.zip` from [the latest release](https://github.com/gnasdev/gn-drive/releases/latest). rclone is bundled.
- First open: the app is signed ad hoc, not with a Developer ID, so macOS blocks a downloaded copy. Open System Settings → Privacy & Security and choose Open Anyway. This is needed again for each new download. Releases up to 0.6.1 also fail the signature check; use a later one.
- After an update macOS treats the app as a new program. With a master password it may ask for access to the keychain item `gn-drive`: choose Always Allow, or Deny and type the master password.
- CLI with rclone:

```bash
VER=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/gnasdev/gn-drive/releases/latest | sed 's#.*/v##')
curl -fsSLO https://github.com/gnasdev/gn-drive/releases/download/v$VER/gn-drive-$VER-macos-arm64.tar.gz
curl -fsSLO https://github.com/gnasdev/gn-drive/releases/download/v$VER/gn-drive-$VER-macos-arm64.tar.gz.sha256
shasum -a 256 -c gn-drive-$VER-macos-arm64.tar.gz.sha256
tar -xzf gn-drive-$VER-macos-arm64.tar.gz    # gn-drive and rclone
```

From 0.7.4, Apply update in the app and `gn-drive self-update` inside `GNDrive.app` replace the whole app, rclone included; quit and reopen it afterwards. Outside the app, `gn-drive self-update` replaces only the `gn-drive` command, not rclone. From 0.7.3 or older, download the new zip by hand once. From 0.7.5, an update installs only files signed with the GN Drive release key ([signing](docs/packaging-rust.md#signing)).

## Build from source

```bash
git clone https://github.com/gnasdev/gn-drive.git
cd gn-drive
task build             # cargo build --workspace
task cli:install:dev   # release CLI -> ~/.local/state/gn-drive/dev/bin/gn-drive
task dev:install       # that, plus "GN Drive Dev.app"
```

Needs Rust 1.95+, [Task](https://taskfile.dev), and `rclone` on `PATH` to run a real sync. `task dev:install` also needs a checkout of the private `ns-gpui` repository (`NS_GPUI_DIR`, default `~/Github/ngosangns/ns-gpui`), as does any build of the window. Test and check commands are in [DEVELOPER.md](./DEVELOPER.md).

## Usage

```bash
gn-drive doctor                        # diagnose the environment
gn-drive run                           # engine in the foreground, headless
gn-drive service install               # opt-in background service
gn-drive service start
gn-drive service status
gn-drive sync push --profile backup    # one-shot sync
gn-drive sync dry-run --profile backup
gn-drive profile list
gn-drive remote list
gn-drive self-update --check
```

Run `gn-drive <subcommand> --help` for flags.

The background service cannot ask for a master password. While one is set, `service install` refuses, and an installed service exits at start and says GN Drive is locked. Keep the GN Drive window open to run schedules, or remove the master password. Do not put the password in an environment variable or a LaunchAgent: it would sit there in plain text.

## Other machines

The picker at the top of the sidebar says which machine the window works on. It always starts on This Mac. **Add Machine…** takes an SSH alias or `user@host` and offers the aliases of `~/.ssh/config`.

- It runs `/usr/bin/ssh` with your own config, keys, agent and known hosts. `ssh <machine>` must already work in Terminal without a password prompt, and its host key must be known: an unknown or changed key is refused, never accepted for you.
- `gn-drive` 0.7.4 or newer must be installed there. A missing or older one is refused with a message; nothing is installed or copied.
- There is no server, no open port and no stored password. The list of names is `~/Library/Application Support/ns-apps/machines.json`, shared by Hearth, Synca, Promptscope and GN Drive.
- The engine runs on that machine (`gn-drive serve --stdio`), with its own flows, accounts, schedules and history. You can edit and run flows, watch and stop runs, and lock or unlock it. Every question names the machine, and a run asks first.
- The engine there ends when you leave, quit, or lose the connection, and a run in progress stops with it. For syncs that must go on, use a schedule and the background service there.
- If the background service there holds the engine, the window offers to stop it. The service starts again when you leave, also after a dropped connection.
- Accounts that sign in through a browser are added in GN Drive on that machine. This Mac's own schedules and syncs keep running meanwhile.

## Configuration

`~/.config/gn-drive/` (override with `GN_DRIVE_CONFIG_DIR`):

```text
gn-drive.db          # SQLite (or .enc when locked)
rclone.conf          # rclone remotes (or .enc when locked)
auth.json            # password hash, rate limit, app settings
service.health       # JSON heartbeat in service mode
gn-drive.lock        # flock advisory lock
gn-drive.pid         # pid file
```

## Documentation

| Doc | Purpose |
|-----|---------|
| [DEVELOPER.md](./DEVELOPER.md) | Setup, tasks, crate map, release |
| [docs/mcp.md](./docs/mcp.md) | MCP server for AI agents (`gn-drive mcp`) |
| [docs/rust-port.md](./docs/rust-port.md) | Swift → Rust module map and data compatibility |
| [docs/gpui/rpc.md](./docs/gpui/rpc.md) | Engine protocol (`gn-drive serve --stdio` and the window) |
| [docs/README.md](./docs/README.md) | Index of the other docs, most of which describe the Go code |

## License

MIT
