---
type: feature
title: "Service Mode"
description: "Opt-in OS background service for headless portal process."
tags: ["feature", "service"]
timestamp: 2026-07-11T00:00:00Z
status: active
---

> **Reference only.** Describes the Go and Vue code (`internal/`, `cmd/`, `frontend/`), not the current Rust engine or GPUI window. See the [docs index](../README.md).

# Service Mode

## Behavior

Users install an OS service only if they want background operation:

```bash
gn-drive service install
gn-drive service start
```

The service process is `gn-drive run --service` (no browser). It cannot ask for a master password, so it does not run while one is set: `install` refuses, and an installed service exits cleanly and reports that GN Drive is locked. Do not put the password in an environment variable or a LaunchAgent.

## Platforms

- Linux: systemd user (default) or system unit
- macOS: launchd LaunchAgent
- Windows: SCM

## Health

When enabled, a health writer updates `service.health` in the config directory on a short interval for external monitors/`doctor`.

## Related

- [Service module](../modules/service.md)
- [CLI](../modules/cli.md)
