# MCP server

`gn-drive mcp` serves the engine to AI agents over the Model Context Protocol
(stdio). It is the same dispatcher as the window and `gn-drive serve --stdio`,
so the data, locks and safety rules are the same.

## Register

```bash
gn-drive mcp [--config-dir <dir>] [--rclone <path>]

# every agent synca manages, from the catalog on GitHub (mcp-catalog.json)
synca mcp import https://raw.githubusercontent.com/gnasdev/gn-drive/main/mcp-catalog.json
```

The catalog registers `$HOME/.local/bin/gn-drive mcp` over stdio (macOS and
Linux). It installs the registration only: a `gn-drive` with the `mcp` command
must already be at that path.

Any other MCP client: command `gn-drive`, argument `mcp`.

## Rules

- **Confirmation.** A tool that can delete or overwrite data is marked
  destructive and needs `confirm: true`. `sync_profile` needs none for a dry run.
- **No credentials.** Secret-named values and credential-looking text are
  returned as `***`. Passwords, keys, tokens and commands in a remote's config
  are refused, and so is writing back a `***`.
- **One owner at a time.** Writes, runs and live status need the GN Drive window
  closed and the background service stopped, else `instance_busy`. Reads of saved
  data, `service_*` and `update_*` work beside them. The server takes the lock per
  call and keeps it only while it has a run or a sign-in going; `service_start`
  answers `service_waiting` while it does.
- **Runs belong to this process.** A run ends when the MCP client exits. Saved
  schedules never fire here; they run in the window or the background service.
- **Master password.** With one set and the app locked, most tools answer
  `locked`. Unlock in the window with "remember" in the keychain, or start the
  server with `GN_DRIVE_PASSWORD` in its environment.

## Feature map

| Feature (RPC method / app) | CLI | MCP tool |
| --- | --- | --- |
| Version | `version`, `--version` | `version` |
| `ping`, `doctor` | `doctor [--data]` | `ping`, `doctor` |
| `state.snapshot` | | `state_snapshot` |
| `logs.read` (and the service log files) | | `logs_read` |
| `auth.status`, `auth.lock` | | `auth_status`, `auth_lock` * |
| `flows.list/get/create/save/delete` | | `flows_list`, `flows_get`, `flows_create`, `flows_save` *, `flows_delete` * |
| `flows.execute/stop` | | `flows_execute` *, `flows_stop` |
| `operations.create/update/delete/reorder` | | `operations_create` *, `operations_update` *, `operations_delete` *, `operations_reorder` |
| `runtime.snapshot/tasks` | | `runtime_snapshot`, `runtime_tasks` |
| `remotes.providers/list/add/test/delete` | `remote list/add/test/delete` | `remotes_providers`, `remotes_list`, `remotes_add`, `remotes_test`, `remotes_delete` * |
| `remotes.oauth.start/complete/cancel` | | `remotes_oauth_start` *, `remotes_oauth_complete`, `remotes_oauth_cancel` |
| `fs.list` (folder browser) | | `fs_list` |
| `profiles.list/get/save/delete` | `profile list/add/delete` | `profiles_list`, `profiles_get`, `profiles_save` *, `profiles_delete` * |
| `schedules.list` | | `schedules_list` |
| `sync.profile/stop` | `sync pull/push/bi/bi-resync/dry-run` | `sync_profile` *, `sync_stop` |
| `boards.list/get/save/delete` | | `boards_list`, `boards_get`, `boards_save` *, `boards_delete` * |
| `boards.execute/stop/status` | `board <id>` | `boards_execute` *, `boards_stop`, `boards_status` |
| `history.list/stats/clear` | | `history_list`, `history_stats`, `history_clear` * |
| `settings.get/set` | | `settings_get`, `settings_set` * |
| `service.status/health` | `service status` | `service_status`, `service_health` |
| `service.install/uninstall/start/stop/restart` | `service install/…` | `service_install` *, `service_uninstall` *, `service_start` *, `service_stop` *, `service_restart` * |
| `update.check/apply` | `self-update [--check]` | `update_check`, `update_apply` * |

\* destructive: needs `confirm: true`.

The window's canvas, inspector and browse actions save through `flows_save`,
`operations_*` and `fs_list`. The use case ranges of
[use-cases.md](gpui/use-cases.md) are mapped in
`crates/gn-drive-core/src/mcp/tools.rs` (`APP_ACTIONS`).

## Not in MCP

| What | Why | Instead |
| --- | --- | --- |
| `auth.setup`, `auth.unlock`, `auth.changePassword`, `auth.removePassword` | The master password would pass through the model | The window |
| Entering a remote password, key or token (`remotes.add` with secrets, `clientSecret`) | Same | The window, or `gn-drive remote add` |
| The browser sign-in step of OAuth | Only a person can sign in | `remotes_oauth_start` returns the link; open it yourself |
| `app.quit` | The MCP client owns the process | Close the client |
| `run`, `serve`, `mcp` commands | They host the engine or a transport | `service_install`, `service_start` |
| `completion` command | Shell completion text | Run it in a shell |
| Custom `execPath` of the service, custom update repository or version | Would run or install an arbitrary program | The RPC protocol |
| Window only: theme, language, layout, canvas zoom and selection, toasts, keyboard | Screen state, no data | The window |

## Kept complete by tests

- every dispatcher method is a tool or in `EXCLUDED_METHODS`;
- every CLI command is in `CLI_COMMANDS` (`gn-drive-cli`);
- every `UC-n` in `use-cases.md` is in `APP_ACTIONS`;
- every tool and excluded method is named in this file.
