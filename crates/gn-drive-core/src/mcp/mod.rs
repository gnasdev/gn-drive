//! Model Context Protocol server over stdio: every dispatcher method as a tool
//! ([`tools`]), with confirmation for destructive ones and no credentials in or
//! out ([`secrets`]).
//!
//! The engine is opened for a call and closed after it, so the window and the
//! service can use the config dir in between. It stays open only while this
//! process has a run or a sign-in going. Saved schedules never fire here.

mod secrets;
#[cfg(test)]
mod tests;
pub mod tools;

use crate::container::{AppContainer, AppError, ContainerOptions};
use crate::instance_lock::{InstanceError, InstanceLocker};
use crate::keychain::SecureStore;
use crate::logger::{LogMode, Logger};
use crate::paths::Paths;
use crate::rclone::RcloneRunner;
use crate::rpc::{Dispatcher, Options, RpcError};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tools::{Needs, Risk, Tool};

const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// How long a call waits for another short-lived owner of the lock.
const LOCK_WAIT: Duration = Duration::from_secs(3);
/// A sign-in the engine gives up on by itself.
const SIGN_IN_LIFE: Duration = Duration::from_secs(11 * 60);
const MAX_LOG_TAIL: u64 = 256 * 1024;

const INSTRUCTIONS: &str = "GN Drive syncs folders with rclone. Read before you write (flows_list, \
profiles_list, remotes_list). Tools marked DESTRUCTIVE need confirm:true; pass it only after the \
user agreed to that exact action, and prefer a dry run first. Writes and runs need the GN Drive \
window closed and the background service stopped (error instance_busy). Master passwords and \
remote passwords are never accepted here.";

pub type Configure = Arc<dyn Fn(&Dispatcher) + Send + Sync>;

#[derive(Clone, Default)]
pub struct McpOptions {
    /// Empty: `GN_DRIVE_CONFIG_DIR`, else `~/.config/gn-drive`.
    pub config_dir: String,
    pub rclone_binary: String,
    pub unlock_password: String,
    pub version: String,
    pub key_store: Option<Arc<dyn SecureStore>>,
    pub rclone_runner: Option<Arc<dyn RcloneRunner>>,
    pub logger: Option<Logger>,
    /// Whether another app that takes no lock owns the config dir.
    pub app_running: Option<fn() -> bool>,
    /// Test seams on each new dispatcher.
    pub configure: Option<Configure>,
}

struct Engine {
    dispatcher: Arc<Dispatcher>,
    lock: Option<InstanceLocker>,
}

impl Engine {
    fn close(self) {
        self.dispatcher.shutdown();
        self.dispatcher.container().close();
        if let Some(lock) = self.lock {
            lock.release();
        }
    }
}

#[derive(Default)]
struct State {
    /// The engine that holds the instance lock.
    engine: Option<Engine>,
    calls: usize,
    sign_ins: Vec<(String, Instant)>,
}

pub struct McpServer {
    options: McpOptions,
    config_dir: String,
    state: Mutex<State>,
}

impl McpServer {
    pub fn new(mut options: McpOptions) -> Arc<McpServer> {
        let config_dir = if options.config_dir.is_empty() {
            Paths::detect().config_dir
        } else {
            options.config_dir.clone()
        };
        if options.version.is_empty() {
            options.version = crate::build_version::CURRENT.into();
        }
        Arc::new(McpServer {
            options,
            config_dir,
            state: Mutex::new(State::default()),
        })
    }

    /// Serve newline-delimited JSON-RPC until the input ends.
    pub fn serve(
        self: &Arc<Self>,
        input: impl BufRead,
        output: impl Write + Send + 'static,
    ) -> std::io::Result<()> {
        let output = Arc::new(Mutex::new(output));
        let reaper = Arc::downgrade(self);
        std::thread::spawn(move || {
            while let Some(server) = reaper.upgrade() {
                server.close_if_idle();
                drop(server);
                std::thread::sleep(Duration::from_millis(500));
            }
        });

        let mut calls: Vec<std::thread::JoinHandle<()>> = Vec::new();
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let server = self.clone();
            let output = output.clone();
            let answer = move || {
                if let Some(reply) = server.handle_line(&line) {
                    let mut out = output.lock();
                    let _ = writeln!(out, "{reply}").and_then(|()| out.flush());
                }
            };
            calls.retain(|h| !h.is_finished());
            // A thread per request: a stop must not wait behind a long call.
            calls.push(std::thread::spawn(answer));
        }
        for call in calls {
            let _ = call.join();
        }
        self.shutdown();
        Ok(())
    }

    /// Stops what still runs here and gives the config dir back.
    pub fn shutdown(&self) {
        let engine = self.state.lock().engine.take();
        if let Some(engine) = engine {
            engine.close();
        }
    }

    /// One message in, at most one reply out.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        let reply = match serde_json::from_str::<Value>(line) {
            Err(_) => failure(Value::Null, -32700, "parse error"),
            Ok(message) => {
                let id = message.get("id").cloned();
                let method = message.get("method").and_then(Value::as_str);
                // Notifications and replies get no answer.
                let (Some(id), Some(method)) = (id, method) else {
                    return None;
                };
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                match self.request(method, &params) {
                    Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                    Err((code, text)) => failure(id, code, &text),
                }
            }
        };
        Some(reply.to_string())
    }

    fn request(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                let asked = params["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOLS
                    .iter()
                    .find(|p| **p == asked)
                    .unwrap_or(&PROTOCOLS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "gn-drive", "version": self.options.version},
                    "instructions": INSTRUCTIONS,
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                Ok(json!({"tools": tools::TOOLS.iter().map(Tool::schema).collect::<Vec<_>>()}))
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or_default();
                let tool = tools::find(name).ok_or((-32602, format!("unknown tool: {name}")))?;
                let arguments = match &params["arguments"] {
                    Value::Null => Map::new(),
                    Value::Object(m) => m.clone(),
                    _ => return Err((-32602, "arguments must be an object".into())),
                };
                Ok(tool_result(self.call(tool, arguments)))
            }
            other => Err((-32601, format!("unknown method: {other}"))),
        }
    }

    /// Run one tool; the result and the error are already redacted.
    pub fn call(&self, tool: &Tool, mut args: Map<String, Value>) -> Result<Value, RpcError> {
        let confirmed = args.remove("confirm") == Some(Value::Bool(true));
        check_arguments(tool, &args, confirmed)?;
        let Some(method) = tool.method else {
            return Ok(json!({"version": self.options.version}));
        };
        if method == "logs.read" {
            match args.remove("source").as_ref().and_then(Value::as_str) {
                None | Some("engine") => {}
                Some("service") => return self.service_log(&args),
                Some(_) => return Err(RpcError::invalid_params("source", None)),
            }
        }

        let result = self.with_engine(tool.needs, |dispatcher| {
            let result = dispatcher.handle(method, Value::Object(args.clone()));
            if let Ok(value) = &result {
                self.note_sign_in(method, &args, value);
            }
            result
        });
        match result {
            Ok(mut value) => {
                secrets::redact(&mut value);
                Ok(value)
            }
            Err(mut e) => {
                e.message = crate::rpc::redact::sanitize(&e.message);
                if let Some(data) = &mut e.data {
                    secrets::redact(data);
                }
                Err(e)
            }
        }
    }

    fn note_sign_in(&self, method: &str, args: &Map<String, Value>, result: &Value) {
        let mut state = self.state.lock();
        match method {
            "remotes.oauth.start" => {
                if let Some(id) = result["sessionID"].as_str() {
                    state.sign_ins.push((id.into(), Instant::now()));
                }
            }
            "remotes.oauth.complete" | "remotes.oauth.cancel" => {
                let done = args.get("sessionID").and_then(Value::as_str);
                state.sign_ins.retain(|(id, _)| Some(id.as_str()) != done);
            }
            _ => {}
        }
    }

    fn with_engine(
        &self,
        needs: Needs,
        run: impl FnOnce(&Dispatcher) -> Result<Value, RpcError>,
    ) -> Result<Value, RpcError> {
        if needs == Needs::Beside {
            return self.run_beside(run);
        }
        let deadline = Instant::now() + LOCK_WAIT;
        let dispatcher = loop {
            let mut state = self.state.lock();
            if let Some(engine) = &state.engine {
                let dispatcher = engine.dispatcher.clone();
                state.calls += 1;
                break dispatcher;
            }
            match self.lock() {
                Ok(lock) => {
                    let engine = self.open(Some(lock))?;
                    let dispatcher = engine.dispatcher.clone();
                    state.engine = Some(engine);
                    state.calls += 1;
                    break dispatcher;
                }
                Err(busy) => {
                    drop(state);
                    if needs == Needs::Shared {
                        return self.run_beside(run);
                    }
                    if Instant::now() >= deadline {
                        return Err(busy);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };
        let result = run(&dispatcher);
        self.state.lock().calls -= 1;
        self.close_if_idle();
        result
    }

    /// Beside the lock's owner, as the command line does.
    fn run_beside(
        &self,
        run: impl FnOnce(&Dispatcher) -> Result<Value, RpcError>,
    ) -> Result<Value, RpcError> {
        let engine = self.open(None)?;
        let result = run(&engine.dispatcher);
        engine.close();
        result
    }

    fn close_if_idle(&self) {
        let mut state = self.state.lock();
        state.sign_ins.retain(|(_, at)| at.elapsed() < SIGN_IN_LIFE);
        let idle = state.calls == 0
            && state.sign_ins.is_empty()
            && state
                .engine
                .as_ref()
                .is_some_and(|e| !e.dispatcher.has_active_work());
        // Closed under the mutex: the next call must find the lock free.
        if idle && let Some(engine) = state.engine.take() {
            engine.close();
        }
    }

    fn lock(&self) -> Result<InstanceLocker, RpcError> {
        if self.options.app_running.is_some_and(|running| running()) {
            return Err(busy("GNDriveApp is running; quit it first".into()));
        }
        InstanceLocker::acquire(&self.config_dir).map_err(|e| match e {
            InstanceError::AnotherInstance { pid } => busy(format!(
                "the GN Drive window, the background service or another client is using the engine{}. \
                 Close the window, or stop the service with service_stop",
                pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
            )),
            other => RpcError::new("internal_error", other.to_string()),
        })
    }

    fn open(&self, lock: Option<InstanceLocker>) -> Result<Engine, RpcError> {
        let o = &self.options;
        let options = |portal_mode| ContainerOptions {
            portal_mode,
            key_store: o.key_store.clone(),
            version: o.version.clone(),
            log_mode: LogMode::Foreground,
            config_dir: self.config_dir.clone(),
            rclone_binary: o.rclone_binary.clone(),
            rclone_runner: o.rclone_runner.clone(),
            unlock_password: o.unlock_password.clone(),
            logger: o.logger.clone(),
        };
        // A portal closes runs left "running", which is only right for the
        // owner of the lock. A locked config can only be opened as a portal.
        let container = match AppContainer::new(options(lock.is_some())) {
            Err(AppError::Locked) => AppContainer::new(options(true)),
            other => other,
        }
        .map_err(|e| match e {
            AppError::RcloneMissing(e) => {
                RpcError::new("rclone_missing", format!("rclone unavailable: {e}"))
            }
            other => RpcError::new(
                "internal_error",
                crate::rpc::redact::sanitize(&other.to_string()),
            ),
        })?;
        if lock.is_some() {
            container.sync_engine.start_manual();
        }
        let dispatcher = Dispatcher::start(
            container,
            &o.rclone_binary,
            Options {
                exit_on_shutdown: false,
                ..Options::default()
            },
        );
        if let Some(configure) = &o.configure {
            configure(&dispatcher);
        }
        Ok(Engine { dispatcher, lock })
    }

    fn service_log(&self, args: &Map<String, Value>) -> Result<Value, RpcError> {
        let limit = match args.get("limit") {
            None => 200,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("limit", None))?,
        }
        .min(2000) as usize;
        let tail = |name: &str| -> Vec<Value> {
            let text = read_tail(&Path::new(&self.config_dir).join(name));
            let lines: Vec<&str> = text.lines().collect();
            lines[lines.len().saturating_sub(limit)..]
                .iter()
                .map(|l| Value::String(crate::rpc::redact::sanitize(l)))
                .collect()
        };
        Ok(json!({"out": tail("gn-drive.out.log"), "err": tail("gn-drive.err.log")}))
    }
}

fn read_tail(path: &Path) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let length = file.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = file.seek(SeekFrom::Start(length.saturating_sub(MAX_LOG_TAIL)));
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    // The first line of a cut file may be half a secret the redactor misses.
    if length > MAX_LOG_TAIL {
        text = text
            .split_once('\n')
            .map(|(_, t)| t.into())
            .unwrap_or_default();
    }
    text
}

fn busy(message: String) -> RpcError {
    RpcError::new("instance_busy", message)
}

fn check_arguments(
    tool: &Tool,
    args: &Map<String, Value>,
    confirmed: bool,
) -> Result<(), RpcError> {
    if let Some(unknown) = args
        .keys()
        .find(|k| !tool.fields().any(|(name, ..)| name == k.as_str()))
    {
        return Err(RpcError::invalid_params(
            unknown,
            Some(&format!("unknown argument: {unknown}")),
        ));
    }
    let dry_run = tool.method == Some("sync.profile")
        && (args.get("dryRun") == Some(&Value::Bool(true))
            || args.get("action").and_then(Value::as_str) == Some("dry-run"));
    if tool.risk == Risk::Destructive && !confirmed && !dry_run {
        return Err(RpcError::new(
            "confirmation_required",
            format!(
                "{} can delete or overwrite data. Tell the user what it will do, then call again with confirm: true",
                tool.name
            ),
        ));
    }
    if tool.risk != Risk::Read && args.values().any(secrets::has_mask) {
        return Err(RpcError::new(
            "invalid_params",
            "a masked value (***) would be written back; leave the field out or use the window",
        ));
    }
    if let Some(Value::Object(config)) = args.get("config")
        && let Some(name) = config.keys().find(|k| secrets::is_secret_name(k))
    {
        return Err(RpcError::new(
            "secret_refused",
            format!(
                "config.{name} is a credential and is not accepted through MCP; use the window or `gn-drive remote add`"
            ),
        ));
    }
    Ok(())
}

fn tool_result(result: Result<Value, RpcError>) -> Value {
    let (body, is_error) = match result {
        Ok(value) => (value, false),
        Err(e) => (
            json!({"error": {"code": e.code, "message": e.message, "data": e.data}}),
            true,
        ),
    };
    json!({
        "content": [{"type": "text", "text": body.to_string()}],
        "isError": is_error,
    })
}

fn failure(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
