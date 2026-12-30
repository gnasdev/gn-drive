# Developer Guide

Contributor notes for GN Drive. User-facing install/usage stays in [README.md](./README.md). Architecture detail lives under [docs/](./docs/).

## Project map

```text
crates/gn-drive-core/     Engine library (auth, store, rclone, engines, rpc::Dispatcher)
crates/gn-drive-cli/      Binary `gn-drive`
Sources/                  Swift engine + CLI + SwiftUI app (old; releases are built from Rust since v0.7.0)
internal/, cmd/, frontend/  Go + Vue reference only — do not extend
docs/gpui/                RPC protocol and use cases the GPUI window codes against
docs/rust-port.md         Swift → Rust module map and data-compat notes
apps/gn-drive-gpui
                          GPUI window. Path-depends on gn-drive-core and calls Dispatcher in-process.
```

## Runtime shape

```text
gn-drive-gpui  --in process-->  rpc::Dispatcher::handle / subscribe
gn-drive serve --stdio     -->  same Dispatcher over NDJSON
Dispatcher --> AppContainer --> auth, store, sync/flow/board engines, rclone
```

**Portal mode** (`gn-drive run`, and `serve`): the process starts while locked. Unlock opens the store and rclone and attaches the engines.

**CLI one-shots** (`sync`, `profile`, `remote`, `board`, …): non-portal. A configured master password needs `GN_DRIVE_PASSWORD` (only `run` and `serve` also take `--password`), or an already-plaintext config.

There is no loopback HTTP server and no embedded SPA in the Rust build.

## Requirements

- Rust **1.95+** (edition 2024)
- **rclone** on `PATH` for a real sync. Tests, smoke, and `task doctor` put a fake rclone first on `PATH` or pass `--rclone`
- Optional: [Task](https://taskfile.dev)
- Swift toolchain only for `task swift:*` and `scripts/gen-compat-fixtures.sh`

## Setup

```bash
git clone https://github.com/gnasdev/gn-drive.git
cd gn-drive
task build
task test
```

## Common commands

| Command | Purpose |
|---------|---------|
| `task build` | `cargo build --workspace` |
| `task test` | `cargo test --workspace` |
| `task check` | `cargo fmt --all -- --check`, `clippy -D warnings`, tests |
| `task test:all` | `task check`, the RPC smoke script and the window tests |
| `task hooks:install` | Once per clone: run the window tests before each push (CI cannot build the window) |
| `task smoke` | `scripts/rpc-smoke.sh` (fake rclone, temp config) |
| `task uat` | user journeys through the built engine with a real rclone on temporary folders (`scripts/uat/`) |
| `task uat:window` | the same through the built window, by keyboard; screenshots in `target/uat-shots` (needs `ns-gpui`, a desktop session) |
| `task cli:install:dev` | Release CLI → `~/.local/state/gn-drive/dev/bin/gn-drive` |
| `task dev:install` | Dev CLI + Dev app (`ns-gpui/scripts/install-dev.sh gn-drive`) |
| `task dev:run` | `cargo run -p gn-drive-gpui` with `GN_DRIVE_MOCK=1` |
| `task dist` | Release CLI. The Dev `.app` bundle comes from `task dev:install` |
| `task swift:*` | Previous SwiftPM tasks (`swift:build`, `swift:test`, `swift:dist`, …) |

The Go server and Vue SPA are reference only. Do not start them for GN Drive development.

## Backend notes

- **Config dir**: `~/.config/gn-drive` (override `GN_DRIVE_CONFIG_DIR`). Files: `auth.json`, `rclone.conf` / `.enc`, `gn-drive.db` / `.enc`, `gn-drive.lock`, `service.health`.
- **Instance lock**: flock under the config dir.
- **Profile / flow actions**: `push` | `bi` | `bi-resync`. Legacy `pull` normalizes to `push`.
- **SQLite schema** is the Swift/Wails schema. Existing `gn-drive.db` files open unchanged. See [docs/rust-port.md](./docs/rust-port.md).
- **OAuth**: only `remotes.oauth.start` spawns `rclone authorize`, and only from that call. `remotes.add` and `gn-drive remote add` pass `--non-interactive` and do not open a browser. Tests use `FakeRunner` / `FakeSpawner`. Never point a test at the real rclone for a token backend.

## Release

`task dist` builds `target/release/gn-drive`. Packing `GN Drive.app` (window + bundled rclone) is not done here. A `v0.6.*` tag runs `.github/workflows/release.yml`, which builds and publishes the Swift app and CLI with `scripts/bundle-app.sh`. Later versions are the Rust app: see `docs/packaging-rust.md`. The script signs the bundle ad hoc (nested binaries first), and CI and the release run `scripts/verify-app-zip.sh` on the final zip. The known self-update asset-name mismatch is documented in `docs/gpui/rpc.md` §14.2.

## GPUI window & dev install

`apps/gn-drive-gpui` depends on this repo's `gn-drive-core` by path and calls `gn_drive_core::rpc::Dispatcher` in-process (`handle(method, params) -> Result<Value, RpcError>`, `subscribe()`). Protocol: `docs/gpui/rpc.md`. Use cases: `docs/gpui/use-cases.md`. Keep that API stable; note any change under rpc.md "Changelog".

| Command | Purpose |
|---------|---------|
| `task check` | fmt, clippy `-D warnings`, `cargo test --workspace` |
| `task cli:install:dev` | Release `gn-drive` → `~/.local/state/gn-drive/dev/bin/gn-drive` (does not touch `~/.local/bin`) |
| `task dev:install` | `cli:install:dev` + `$NS_GPUI_DIR/scripts/install-dev.sh gn-drive` |
| `task dev:run` | `cargo run -p gn-drive-gpui` in `$NS_GPUI_DIR`, with `GN_DRIVE_MOCK=1` |

`NS_GPUI_DIR` defaults to `~/Github/ngosangns/ns-gpui`.

Safety: temp `GN_DRIVE_CONFIG_DIR`, fake rclone (`--rclone` or a temp `PATH`). Never `config create` / `reconnect` / `authorize` against a token backend, and never loop those tests. Do not launch `/Applications/GN Drive.app`. `task dev:run` stays on `GN_DRIVE_MOCK=1` unless you pass a fake rclone and a temp config yourself.

## Docs

[docs/README.md](./docs/README.md) is the index: it says which docs describe the current code. When behavior changes, update the smallest set of current docs.

## Layout conventions

- `AppContainer` is the composition root. Engines are created before the data plane; store and rclone attach on unlock.
- English comments for non-obvious contracts only.
- Unit tests sit next to the module. Crate integration tests: `crates/gn-drive-core/tests/`, `crates/gn-drive-cli/tests/`.
- Do not print secrets. Do not read the user's real config, keychain, or launchd from tests.
