//! The MCP tool table and what is deliberately left out of it.
//!
//! Every dispatcher method is either a tool here or listed in
//! [`EXCLUDED_METHODS`]; tests fail when a new method is in neither.

use serde_json::{Map, Value, json};

/// What a tool can do to the user's data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    /// Changes nothing.
    Read,
    /// Adds or stops something; loses nothing.
    Write,
    /// Can delete or overwrite data: needs `confirm: true`.
    Destructive,
}

/// What a tool needs from the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Needs {
    /// The config dir's instance lock: it writes, runs, or reads what only the
    /// running process knows.
    Lock,
    /// Saved data, readable beside the window or the service (as the CLI does).
    Shared,
    /// Never the lock: a service being started needs it for itself.
    Beside,
}

pub struct Tool {
    pub name: &'static str,
    /// Dispatcher method; `None` for a tool answered by the MCP server itself.
    pub method: Option<&'static str>,
    pub risk: Risk,
    pub needs: Needs,
    /// `name:type` words; a trailing `!` marks a required one.
    pub params: &'static str,
    pub description: &'static str,
}

const fn t(
    name: &'static str,
    method: &'static str,
    risk: Risk,
    needs: Needs,
    params: &'static str,
    description: &'static str,
) -> Tool {
    Tool {
        name,
        method: Some(method),
        risk,
        needs,
        params,
        description,
    }
}

use Needs::{Beside, Lock, Shared};
use Risk::{Destructive, Read, Write};

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "version",
        method: None,
        risk: Read,
        needs: Shared,
        params: "",
        description: "GN Drive version of this MCP server.",
    },
    t(
        "ping",
        "ping",
        Read,
        Shared,
        "",
        "Check that the engine answers.",
    ),
    t(
        "doctor",
        "doctor",
        Read,
        Shared,
        "includeDataFiles:boolean",
        "Check rclone, the config dir, the database and the lock state.",
    ),
    t(
        "state_snapshot",
        "state.snapshot",
        Read,
        Shared,
        "sections:strings",
        "Several kinds of saved state in one call.",
    ),
    t(
        "logs_read",
        "logs.read",
        Read,
        Shared,
        "source:string limit:integer level:string since:integer",
        "Log lines. source \"service\" reads the background service's log files; \"engine\" (default) the lines of this MCP server's current engine session.",
    ),
    t(
        "auth_status",
        "auth.status",
        Read,
        Shared,
        "",
        "Whether a master password is set and the app is unlocked. Passwords are never entered through MCP.",
    ),
    t(
        "auth_lock",
        "auth.lock",
        Destructive,
        Lock,
        "",
        "Lock the app and encrypt the config. MCP cannot unlock it again: the user has to, in the window.",
    ),
    t(
        "flows_list",
        "flows.list",
        Read,
        Shared,
        "",
        "List flows with their operations.",
    ),
    t(
        "flows_get",
        "flows.get",
        Read,
        Shared,
        "id:string!",
        "One flow with its operations and canvas.",
    ),
    t(
        "flows_create",
        "flows.create",
        Write,
        Lock,
        "name:string id:string canvasJSON:string canvas:object",
        "Create an empty flow.",
    ),
    t(
        "flows_save",
        "flows.save",
        Destructive,
        Lock,
        "flow:object!",
        "Replace a whole flow: name, schedule (scheduleEnabled, scheduleCron), canvasJSON and ALL operations (id, sourceRemote, sourcePath, targetRemote, targetPath, action push|bi|bi-resync, syncConfig, sortOrder). Operations left out are deleted. Read it with flows_get first. A saved schedule runs only while the window or the background service runs.",
    ),
    t(
        "flows_delete",
        "flows.delete",
        Destructive,
        Lock,
        "id:string!",
        "Delete a flow, its operations and its schedule.",
    ),
    t(
        "flows_execute",
        "flows.execute",
        Destructive,
        Lock,
        "id:string! allowEmptySource:strings",
        "Run a flow in the background; a sync can overwrite and delete files at the target. allowEmptySource lists operation ids the user allowed to empty their target. Follow it with runtime_snapshot; the run ends if this MCP server exits.",
    ),
    t(
        "flows_stop",
        "flows.stop",
        Write,
        Lock,
        "id:string!",
        "Stop a flow this MCP server is running.",
    ),
    t(
        "operations_create",
        "operations.create",
        Destructive,
        Lock,
        "flowID:string! operation:object!",
        "Add an operation to a flow; a scheduled flow will run it.",
    ),
    t(
        "operations_update",
        "operations.update",
        Destructive,
        Lock,
        "flowID:string! operationID:string! patch:object!",
        "Change fields of one operation (paths, remotes, action, syncConfig).",
    ),
    t(
        "operations_delete",
        "operations.delete",
        Destructive,
        Lock,
        "flowID:string! operationID:string!",
        "Delete one operation.",
    ),
    t(
        "operations_reorder",
        "operations.reorder",
        Write,
        Lock,
        "flowID:string! operationIDs:strings!",
        "Change the order operations run in.",
    ),
    t(
        "runtime_snapshot",
        "runtime.snapshot",
        Read,
        Lock,
        "",
        "Status, progress and log of flows run by this MCP server.",
    ),
    t(
        "runtime_tasks",
        "runtime.tasks",
        Read,
        Lock,
        "",
        "Sync tasks active in this MCP server.",
    ),
    t(
        "remotes_providers",
        "remotes.providers",
        Read,
        Shared,
        "refresh:boolean",
        "rclone provider types and their options.",
    ),
    t(
        "remotes_list",
        "remotes.list",
        Read,
        Shared,
        "",
        "List configured rclone remotes (names and types, no credentials).",
    ),
    t(
        "remotes_add",
        "remotes.add",
        Write,
        Lock,
        "name:string! type:string! config:object",
        "Add a remote that needs no secret. Passwords, keys and tokens are refused here: use the window or `gn-drive remote add`. An OAuth type answers oauth_required.",
    ),
    t(
        "remotes_test",
        "remotes.test",
        Read,
        Shared,
        "name:string!",
        "Check that a remote can be listed.",
    ),
    t(
        "remotes_delete",
        "remotes.delete",
        Destructive,
        Lock,
        "name:string!",
        "Delete a remote and its stored credentials.",
    ),
    t(
        "remotes_oauth_start",
        "remotes.oauth.start",
        Destructive,
        Lock,
        "type:string!",
        "Start a browser sign-in for a new remote. Only when the user asks: it may open their browser. Give the user authURL; they sign in themselves.",
    ),
    t(
        "remotes_oauth_complete",
        "remotes.oauth.complete",
        Write,
        Lock,
        "sessionID:string! name:string! type:string config:object",
        "Create the remote after the user finished signing in. The token stays inside the engine.",
    ),
    t(
        "remotes_oauth_cancel",
        "remotes.oauth.cancel",
        Write,
        Lock,
        "sessionID:string!",
        "Cancel a pending sign-in.",
    ),
    t(
        "fs_list",
        "fs.list",
        Read,
        Shared,
        "path:string! recursive:boolean limit:integer",
        "List a folder: an absolute path or remote:path.",
    ),
    t(
        "profiles_list",
        "profiles.list",
        Read,
        Shared,
        "",
        "List sync profiles.",
    ),
    t(
        "profiles_get",
        "profiles.get",
        Read,
        Shared,
        "name:string!",
        "One profile.",
    ),
    t(
        "profiles_save",
        "profiles.save",
        Destructive,
        Lock,
        "profile:object!",
        "Create or overwrite a profile by name (name, from, to, direction push|bi|bi-resync, parallel, bandwidth, dryRun, filters).",
    ),
    t(
        "profiles_delete",
        "profiles.delete",
        Destructive,
        Lock,
        "name:string!",
        "Delete a profile.",
    ),
    t(
        "schedules_list",
        "schedules.list",
        Read,
        Shared,
        "",
        "Legacy profile schedules. Flow schedules are on the flows.",
    ),
    t(
        "sync_profile",
        "sync.profile",
        Destructive,
        Lock,
        "profile:string! action:string dryRun:boolean wait:boolean allowEmptySource:boolean",
        "Sync a profile (action pull|push|bi|bi-resync|dry-run). Can overwrite and delete files; confirm is not needed with dryRun true or action dry-run. wait true returns when it finishes.",
    ),
    t(
        "sync_stop",
        "sync.stop",
        Write,
        Lock,
        "taskID:string!",
        "Stop a sync task.",
    ),
    t(
        "boards_list",
        "boards.list",
        Read,
        Shared,
        "",
        "List boards (legacy).",
    ),
    t(
        "boards_get",
        "boards.get",
        Read,
        Shared,
        "id:string!",
        "One board.",
    ),
    t(
        "boards_save",
        "boards.save",
        Destructive,
        Lock,
        "board:object!",
        "Create or replace a board (id, name, nodes, edges).",
    ),
    t(
        "boards_delete",
        "boards.delete",
        Destructive,
        Lock,
        "id:string!",
        "Delete a board.",
    ),
    t(
        "boards_execute",
        "boards.execute",
        Destructive,
        Lock,
        "id:string! stopOnError:boolean allowEmptySource:boolean",
        "Run a board in the background; can overwrite and delete files.",
    ),
    t(
        "boards_stop",
        "boards.stop",
        Write,
        Lock,
        "id:string!",
        "Stop a board this MCP server is running.",
    ),
    t(
        "boards_status",
        "boards.status",
        Read,
        Lock,
        "id:string!",
        "Status of a board run in this MCP server.",
    ),
    t(
        "history_list",
        "history.list",
        Read,
        Shared,
        "limit:integer offset:integer profile:string",
        "Past runs.",
    ),
    t(
        "history_stats",
        "history.stats",
        Read,
        Shared,
        "",
        "Totals over past runs.",
    ),
    t(
        "history_clear",
        "history.clear",
        Destructive,
        Lock,
        "",
        "Delete all run history.",
    ),
    t(
        "settings_get",
        "settings.get",
        Read,
        Shared,
        "",
        "App settings.",
    ),
    t(
        "settings_set",
        "settings.set",
        Destructive,
        Lock,
        "settings:object!",
        "Overwrite app settings (notificationsEnabled, debugMode, minimizeToTray, startAtLogin).",
    ),
    t(
        "service_status",
        "service.status",
        Read,
        Beside,
        "scope:string",
        "Background service status (scope user|system).",
    ),
    t(
        "service_health",
        "service.health",
        Read,
        Beside,
        "",
        "The background service's health file.",
    ),
    t(
        "service_install",
        "service.install",
        Destructive,
        Beside,
        "scope:string",
        "Install the background service; it runs saved schedules for real.",
    ),
    t(
        "service_uninstall",
        "service.uninstall",
        Destructive,
        Beside,
        "scope:string",
        "Remove the background service.",
    ),
    t(
        "service_start",
        "service.start",
        Destructive,
        Beside,
        "scope:string",
        "Start the background service; it runs saved schedules for real.",
    ),
    t(
        "service_stop",
        "service.stop",
        Destructive,
        Beside,
        "scope:string",
        "Stop the background service and any sync it is running.",
    ),
    t(
        "service_restart",
        "service.restart",
        Destructive,
        Beside,
        "scope:string",
        "Restart the background service.",
    ),
    t(
        "update_check",
        "update.check",
        Read,
        Beside,
        "",
        "Look for a newer signed release.",
    ),
    t(
        "update_apply",
        "update.apply",
        Destructive,
        Beside,
        "force:boolean",
        "Replace the installed GN Drive with the latest signed release.",
    ),
];

/// Dispatcher methods that are not tools, and why.
pub const EXCLUDED_METHODS: &[(&str, &str)] = &[
    (
        "auth.setup",
        "the master password would pass through the model; set it in the window",
    ),
    (
        "auth.unlock",
        "the master password would pass through the model; unlock in the window, or start the server with GN_DRIVE_PASSWORD",
    ),
    (
        "auth.changePassword",
        "both passwords would pass through the model; use the window",
    ),
    (
        "auth.removePassword",
        "the password would pass through the model; use the window",
    ),
    (
        "app.quit",
        "ends the engine host; the MCP client already owns this process",
    ),
];

/// Command line leaves and the tools that do the same, or why there is none.
pub const CLI_COMMANDS: &[(&str, &str)] = &[
    (
        "run",
        "excluded: a long-running engine host; use service_install and service_start",
    ),
    (
        "serve",
        "excluded: the NDJSON transport of the same methods",
    ),
    ("mcp", "excluded: this server"),
    (
        "completion",
        "excluded: shell completion text for a terminal",
    ),
    ("service install", "service_install"),
    ("service uninstall", "service_uninstall"),
    ("service start", "service_start"),
    ("service stop", "service_stop"),
    ("service status", "service_status"),
    ("service restart", "service_restart"),
    ("sync pull", "sync_profile"),
    ("sync push", "sync_profile"),
    ("sync bi", "sync_profile"),
    ("sync bi-resync", "sync_profile"),
    ("sync dry-run", "sync_profile"),
    ("board", "boards_execute"),
    ("profile list", "profiles_list"),
    ("profile add", "profiles_save"),
    ("profile delete", "profiles_delete"),
    ("remote list", "remotes_list"),
    ("remote add", "remotes_add"),
    ("remote test", "remotes_test"),
    ("remote delete", "remotes_delete"),
    ("self-update", "update_check update_apply"),
    ("version", "version"),
    ("doctor", "doctor"),
];

/// Where each section of `docs/gpui/use-cases.md` lives in MCP: inclusive
/// `UC-n` ranges, then tools, or `window:` for what is only on screen.
pub const APP_ACTIONS: &[(u32, u32, &str)] = &[
    (1, 3, "excluded: master password setup; auth_status"),
    (
        4,
        7,
        "excluded: unlock with the master password; auth_status",
    ),
    (8, 9, "auth_lock"),
    (
        10,
        13,
        "excluded: master password change/removal and keychain; auth_status",
    ),
    (
        14,
        21,
        "window: quit, language, theme, toasts, routing, layout",
    ),
    (
        22,
        28,
        "flows_list flows_create flows_execute flows_stop flows_delete remotes_list",
    ),
    (29, 35, "flows_get flows_save"),
    (36, 44, "flows_execute flows_stop runtime_snapshot"),
    (45, 48, "flows_list flows_save flows_create"),
    (
        49,
        74,
        "flows_get flows_save operations_create operations_update operations_delete operations_reorder runtime_snapshot",
    ),
    (
        75,
        93,
        "flows_get flows_save operations_update remotes_list fs_list",
    ),
    (94, 111, "runtime_snapshot runtime_tasks history_list"),
    (
        112,
        124,
        "remotes_list remotes_test remotes_delete remotes_providers remotes_add remotes_oauth_start remotes_oauth_complete remotes_oauth_cancel",
    ),
    (125, 132, "fs_list"),
    (
        133,
        137,
        "profiles_list profiles_get profiles_save profiles_delete schedules_list",
    ),
    (
        138,
        142,
        "boards_list boards_get boards_save boards_delete boards_execute boards_stop boards_status",
    ),
    (143, 143, "auth_status auth_lock; password changes excluded"),
    (144, 144, "settings_get settings_set"),
    (
        145,
        148,
        "service_status service_install service_uninstall service_start service_stop service_restart",
    ),
    (
        149,
        150,
        "version update_check history_list history_stats history_clear",
    ),
    (151, 152, "service_health settings_get"),
    (153, 157, "update_check update_apply version"),
    (
        158,
        161,
        "excluded: engine hosting by `gn-drive run` and the instance lock",
    ),
    (
        162,
        167,
        "sync_profile boards_execute profiles_list remotes_list update_apply doctor",
    ),
    (
        168,
        169,
        "excluded: shell completion and the serve transport",
    ),
    (170, 174, "logs_read doctor service_health"),
    (
        175,
        196,
        "window: legacy-only features that the app does not have",
    ),
    (
        197,
        204,
        "window: loading, errors, confirmations (confirm:true here), keyboard, accessibility, language, lifecycle",
    ),
];

pub fn find(name: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.name == name)
}

impl Tool {
    /// `(name, type, required)` for each parameter.
    pub fn fields(&self) -> impl Iterator<Item = (&'static str, &'static str, bool)> {
        self.params.split_whitespace().map(|word| {
            let (word, required) = match word.strip_suffix('!') {
                Some(w) => (w, true),
                None => (word, false),
            };
            let (name, kind) = word.split_once(':').unwrap_or((word, "string"));
            (name, kind, required)
        })
    }

    /// The `tools/list` entry.
    pub fn schema(&self) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for (name, kind, is_required) in self.fields() {
            let schema = match kind {
                "strings" => json!({"type": "array", "items": {"type": "string"}}),
                other => json!({"type": other}),
            };
            properties.insert(name.into(), schema);
            if is_required {
                required.push(name);
            }
        }
        let mut description = self.description.to_string();
        if self.risk == Destructive {
            properties.insert(
                "confirm".into(),
                json!({"type": "boolean", "description": "true only after the user agreed to this exact action"}),
            );
            description = format!("DESTRUCTIVE, needs confirm:true. {description}");
        }
        json!({
            "name": self.name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
            "annotations": {
                "readOnlyHint": self.risk == Read,
                "destructiveHint": self.risk == Destructive,
                "openWorldHint": false,
            },
        })
    }
}
