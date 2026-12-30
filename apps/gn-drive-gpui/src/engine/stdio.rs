//! Opt-in fallback backend: a `gn-drive serve --stdio` child speaking NDJSON.
//!
//! Selected with `GN_DRIVE_BACKEND=stdio`, and the only real backend when the
//! `core` feature is off. The in-process core is the default otherwise.
//!
//! The same child over SSH is how the window works on another machine: the
//! engine runs there, and ends there when the connection does.

use crate::i18n::{t, tf};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use ns_ui::Machine;

use super::{Backend, Frame, Inbox, LinkStatus, home};

/// More than any reply. Another machine must not fill this one's memory.
const MAX_LINE: u64 = 64 * 1024 * 1024;

/// Characters kept of one line of stderr.
const MAX_NOTE: usize = 4096;

/// How long the service of another machine gets to let go of its engine.
const SERVICE_WAIT: Duration = Duration::from_secs(20);

/// Stops the background service, and starts it again in a while even if this
/// connection is gone by then. The service waits for the engine: launchd keeps
/// starting it until the window lets go.
// i18n:off A shell script.
const STOP_SERVICE: &str = r#"PATH="$HOME/.local/bin:$PATH:/opt/homebrew/bin:/usr/local/bin:/Applications/GNDrive.app/Contents/MacOS"
export PATH
nohup sh -c 'sleep 45; exec gn-drive service start' </dev/null >/dev/null 2>&1 &
exec gn-drive service stop"#;
// i18n:on

struct Shared {
    /// Where the engine runs; None is this Mac.
    machine: Option<Machine>,
    /// Until when an engine held by the service is worth another try.
    service_stops: Mutex<Option<Instant>>,
    out: Mutex<Option<ChildStdin>>,
    inbox: Inbox,
    status: Mutex<LinkStatus>,
    child: Mutex<Option<Child>>,
    hello: Mutex<Option<Value>>,
    stopped: AtomicBool,
    supervising: AtomicBool,
    healthy: AtomicBool,
    fatal: AtomicBool,
    stderr: Mutex<VecDeque<String>>,
}

impl Shared {
    fn new(machine: Option<Machine>) -> Self {
        Self {
            machine,
            service_stops: Mutex::new(None),
            out: Mutex::new(None),
            inbox: Inbox::default(),
            status: Mutex::new(LinkStatus::Starting),
            child: Mutex::new(None),
            hello: Mutex::new(None),
            stopped: AtomicBool::new(false),
            supervising: AtomicBool::new(false),
            healthy: AtomicBool::new(false),
            fatal: AtomicBool::new(false),
            stderr: Mutex::new(VecDeque::new()),
        }
    }

    fn set_status(&self, status: LinkStatus) {
        *self.status.lock().unwrap() = status;
    }
}

pub(crate) struct StdioBackend {
    shared: Arc<Shared>,
}

impl StdioBackend {
    pub(crate) fn new(machine: Option<Machine>) -> Self {
        let shared = Arc::new(Shared::new(machine));
        spawn_supervisor(shared.clone());
        Self { shared }
    }
}

impl Backend for StdioBackend {
    fn call(&self, id: u64, method: &str, params: Value) -> Result<(), String> {
        let line = serde_json::to_string(&json!({
            "id": id, "method": method, "params": params
        }))
        .map_err(|error| error.to_string())?;
        let mut out = self.shared.out.lock().unwrap();
        match out.as_mut() {
            Some(writer) => writer
                .write_all(line.as_bytes())
                .and_then(|_| writer.write_all(b"\n"))
                .and_then(|_| writer.flush())
                .map_err(|error| tf("engine write failed: {error}", &[("error", &error)])),
            None => Err(t("engine is not connected").into()),
        }
    }

    fn poll(&self) -> Vec<Frame> {
        self.shared.inbox.drain()
    }

    fn status(&self) -> LinkStatus {
        self.shared.status.lock().unwrap().clone()
    }

    fn hello(&self) -> Option<Value> {
        self.shared.hello.lock().unwrap().clone()
    }

    fn stderr_tail(&self) -> Vec<String> {
        self.shared.stderr.lock().unwrap().iter().cloned().collect()
    }

    fn retry(&self) {
        restart(&self.shared);
    }

    fn stop_service(&self) {
        let Some(machine) = self.shared.machine.clone() else {
            return;
        };
        self.shared.set_status(LinkStatus::Starting);
        let shared = self.shared.clone();
        thread::spawn(move || {
            if let Err(error) = ns_ui::remote_script(&machine, STOP_SERVICE, &[]) {
                shared.set_status(LinkStatus::Fatal {
                    code: "instance_busy".into(),
                    message: tf(
                        "The background service did not stop: {error}",
                        &[("error", &error)],
                    ),
                    holder: Some("service".into()),
                });
                return;
            }
            // Left meanwhile: an engine started now would belong to no window.
            if shared.stopped.load(Ordering::SeqCst) {
                return;
            }
            *shared.service_stops.lock().unwrap() = Some(Instant::now() + SERVICE_WAIT);
            restart(&shared);
        });
    }

    fn shutdown(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        if let Some(writer) = self.shared.out.lock().unwrap().as_mut() {
            let line = "{\"id\":0,\"method\":\"app.quit\",\"params\":{}}\n";
            let _ = writer.write_all(line.as_bytes());
            let _ = writer.flush();
        }
        // Dropping stdin is the EOF the child uses to finish the quit.
        *self.shared.out.lock().unwrap() = None;
        let child = self.shared.child.lock().unwrap().take();
        if let Some(mut child) = child {
            thread::spawn(move || {
                let start = std::time::Instant::now();
                while start.elapsed() < Duration::from_millis(800) {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => return,
                        Ok(None) => thread::sleep(Duration::from_millis(40)),
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
            });
        }
        self.shared.set_status(LinkStatus::Stopped);
    }
}

/// The service was told to stop and still holds the engine.
fn service_still_stopping(shared: &Shared, fatal: &Value) -> bool {
    let mut until = shared.service_stops.lock().unwrap();
    let busy = fatal.pointer("/data/code").and_then(Value::as_str) == Some("instance_busy");
    if busy && until.is_some_and(|until| Instant::now() < until) {
        return true;
    }
    *until = None;
    false
}

/// Locate the `gn-drive` CLI for the stdio fallback. Only used when
/// `GN_DRIVE_BACKEND=stdio` (or the `core` feature is disabled).
fn resolve_binary() -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("GN_DRIVE_BIN") {
        let path = path.trim();
        if !path.is_empty() {
            let candidate = PathBuf::from(path);
            if candidate.is_file() {
                return Ok(candidate);
            }
            return Err(tf(
                "GN_DRIVE_BIN points at {path}, which is not a file.",
                &[("path", &path)],
            ));
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("gn-drive");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    let home = home();
    let dev = PathBuf::from(&home).join(".local/state/gn-drive/dev/bin/gn-drive");
    if dev.is_file() {
        return Ok(dev);
    }
    let bundled = PathBuf::from("/Applications/GNDrive.app/Contents/MacOS/gn-drive");
    if bundled.is_file() {
        return Ok(bundled);
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let candidate = PathBuf::from(dir).join("gn-drive");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(t(
        "The stdio engine fallback needs the `gn-drive` CLI, but it was not found. \
         Put `gn-drive` on PATH or set GN_DRIVE_BIN, or unset GN_DRIVE_BACKEND to use \
         the built-in engine.",
    )
    .to_string())
}

fn restart(shared: &Arc<Shared>) {
    shared.fatal.store(false, Ordering::SeqCst);
    shared.stopped.store(false, Ordering::SeqCst);
    shared.set_status(LinkStatus::Starting);
    if !shared.supervising.load(Ordering::SeqCst) {
        spawn_supervisor(shared.clone());
    }
}

/// `serve --stdio`, here or on another machine. `Err` is a fatal code and text.
fn serve_command(machine: Option<&Machine>) -> Result<Command, (&'static str, String)> {
    let args = ["serve", "--stdio"].map(String::from);
    if machine.is_some() {
        return ns_ui::tool_command(machine, crate::REMOTE.tool, &args)
            .map_err(|error| ("remote_unreachable", error));
    }
    let mut command = Command::new(resolve_binary().map_err(|error| ("binary_missing", error))?);
    command.args(args);
    Ok(command)
}

/// One line without its end, `None` at the end of the stream or past the limit.
fn read_line(reader: &mut impl BufRead) -> Option<String> {
    let mut line = Vec::new();
    let read = reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut line);
    if read.ok()? == 0 || line.len() as u64 == MAX_LINE {
        return None;
    }
    Some(String::from_utf8_lossy(&line).trim_end().to_string())
}

fn spawn_supervisor(shared: Arc<Shared>) {
    if shared.supervising.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(move || {
        let mut attempt = 0usize;
        loop {
            if shared.stopped.load(Ordering::SeqCst) {
                break;
            }
            shared.set_status(LinkStatus::Starting);
            let mut command = match serve_command(shared.machine.as_ref()) {
                Ok(command) => command,
                Err((code, message)) => {
                    shared.set_status(LinkStatus::Fatal {
                        code: code.into(),
                        message,
                        holder: None,
                    });
                    shared.fatal.store(true, Ordering::SeqCst);
                    break;
                }
            };
            let spawned = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn();
            let mut child = match spawned {
                Ok(child) => child,
                Err(error) => {
                    shared.set_status(LinkStatus::Fatal {
                        code: "spawn_failed".into(),
                        message: tf(
                            "Could not start {1}: {error}",
                            &[("1", &command.get_program().display()), ("error", &error)],
                        ),
                        holder: None,
                    });
                    shared.fatal.store(true, Ordering::SeqCst);
                    break;
                }
            };
            shared.healthy.store(false, Ordering::SeqCst);
            shared.stderr.lock().unwrap().clear();
            *shared.out.lock().unwrap() = child.stdin.take();
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            if let Some(stdout) = stdout {
                let shared = shared.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    while let Some(line) = read_line(&mut reader) {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        let event = value.get("event").and_then(Value::as_str);
                        match event {
                            // The service is on its way out: not an answer yet.
                            Some("fatal") if service_still_stopping(&shared, &value) => continue,
                            Some("hello") => {
                                let data = value.get("data").cloned().unwrap_or(Value::Null);
                                *shared.hello.lock().unwrap() = Some(data);
                                *shared.service_stops.lock().unwrap() = None;
                                shared.healthy.store(true, Ordering::SeqCst);
                                shared.set_status(LinkStatus::Ready);
                            }
                            Some("fatal") => {
                                shared.set_status(super::fatal_status(
                                    value.get("data").unwrap_or(&Value::Null),
                                ));
                                shared.fatal.store(true, Ordering::SeqCst);
                            }
                            _ => {}
                        }
                        shared.inbox.push(value);
                    }
                    *shared.out.lock().unwrap() = None;
                });
            }
            if let Some(stderr) = stderr {
                let shared = shared.clone();
                thread::spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    while let Some(line) = read_line(&mut reader) {
                        if line.trim().is_empty() {
                            continue;
                        }
                        // Keep the tail; the window can show it when startup fails.
                        let line = line.chars().take(MAX_NOTE).collect();
                        let mut tail = shared.stderr.lock().unwrap();
                        tail.push_back(line);
                        while tail.len() > 40 {
                            tail.pop_front();
                        }
                    }
                });
            }
            *shared.child.lock().unwrap() = Some(child);
            let exit = loop {
                if shared.stopped.load(Ordering::SeqCst) {
                    if let Some(mut child) = shared.child.lock().unwrap().take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    break None;
                }
                let waited = {
                    let mut guard = shared.child.lock().unwrap();
                    match guard.as_mut() {
                        Some(child) => child.try_wait(),
                        None => break None,
                    }
                };
                match waited {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) => thread::sleep(Duration::from_millis(120)),
                    Err(_) => break None,
                }
            };
            let _ = shared.child.lock().unwrap().take();
            *shared.out.lock().unwrap() = None;
            if shared.stopped.load(Ordering::SeqCst) {
                break;
            }
            if shared.fatal.load(Ordering::SeqCst) {
                break;
            }
            if shared.service_stops.lock().unwrap().is_some() {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            // Never got there: waiting does not fix a name, a key or a missing
            // program, so say what is wrong instead of trying for ever.
            if let Some(machine) = &shared.machine
                && !shared.healthy.load(Ordering::SeqCst)
                && shared.hello.lock().unwrap().is_none()
            {
                // What ssh wrote may still be on its way through the reader.
                thread::sleep(Duration::from_millis(100));
                let said: Vec<String> = shared.stderr.lock().unwrap().iter().cloned().collect();
                shared.set_status(LinkStatus::Fatal {
                    code: "remote_unreachable".into(),
                    message: ns_ui::explain(machine, crate::REMOTE.tool, &said.join("\n")),
                    holder: None,
                });
                shared.fatal.store(true, Ordering::SeqCst);
                break;
            }
            attempt = if shared.healthy.load(Ordering::SeqCst) {
                0
            } else {
                attempt + 1
            };
            let delay = [1u64, 2, 4, 8, 16, 30][attempt.min(5)];
            let reason = match exit {
                Some(status) => tf("engine exited ({status})", &[("status", &status)]),
                None => t("engine exited").into(),
            };
            shared.set_status(LinkStatus::Restarting {
                delay,
                reason: reason.clone(),
            });
            thread::sleep(Duration::from_secs(delay));
        }
        shared.supervising.store(false, Ordering::SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    // i18n:off A pretend ssh and engine.
    /// `box` runs a `gn-drive` whose service holds the engine until it is
    /// stopped; `off` never answers.
    const FAKE_SSH: &str = r#"#!/bin/sh
here=$(dirname "$0")
for last; do :; done
case " $* " in *" -- off "*) echo "ssh: connect to host off port 22: Connection refused" >&2; exit 255 ;; esac
PATH="$here:$PATH" HOME="$here" exec /bin/sh -c "$last"
"#;
    const FAKE_ENGINE: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo "$*" >>"$here/calls"
case "$1 $2" in
"service stop") sleep 0.5; rm "$here/service" ;;
"serve --stdio")
  if [ -f "$here/service" ]; then
    echo '{"event":"fatal","data":{"code":"instance_busy","message":"busy","holder":"service"}}'
    exit 3
  fi
  echo '{"event":"hello","data":{"version":"9.9.9"}}'
  while read -r line; do echo "$line" >>"$here/calls"; done ;;
esac
"#;

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "waited for {what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_engine_on_another_machine_says_what_is_wrong_and_ends_with_the_window() {
        let dir = std::env::temp_dir().join(format!("gnd-ssh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The later start outlives this folder, and would then find the real
        // `gn-drive` of whoever runs the test.
        let nohup = "#!/bin/sh\nexit 0\n";
        for (name, text) in [
            ("ssh", FAKE_SSH),
            ("gn-drive", FAKE_ENGINE),
            ("nohup", nohup),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(dir.join(name), mode).unwrap();
        }
        std::fs::write(dir.join("service"), "").unwrap();
        // SAFETY: no other test of this binary starts ssh.
        unsafe { std::env::set_var("NS_SSH", dir.join("ssh")) };
        let machine = |name: &str| Machine::parse(name).ok();

        let off = StdioBackend::new(machine("off"));
        until("the refusal", || {
            matches!(off.status(), LinkStatus::Fatal { .. })
        });
        let LinkStatus::Fatal { code, message, .. } = off.status() else {
            unreachable!()
        };
        assert_eq!(code, "remote_unreachable");
        assert!(message.contains("off did not answer"), "{message}");

        let there = StdioBackend::new(machine("box"));
        until("the busy engine", || {
            matches!(there.status(), LinkStatus::Fatal { .. })
        });
        assert!(
            matches!(there.status(), LinkStatus::Fatal { holder, .. } if holder.as_deref() == Some("service"))
        );
        there.stop_service();
        until("the engine", || there.status().is_ready());
        assert_eq!(there.hello().unwrap()["version"], "9.9.9");
        there
            .call(7, "flows.stop", json!({"id": "it's $(odd)"}))
            .unwrap();
        there.shutdown();
        let calls = || std::fs::read_to_string(dir.join("calls")).unwrap();
        until("the goodbye", || calls().contains("app.quit"));
        assert!(calls().contains("it's $(odd)"));
        assert_eq!(there.status(), LinkStatus::Stopped);

        // Leaving while the service is still being stopped: no engine is
        // started there for a window that is gone.
        std::fs::write(dir.join("service"), "").unwrap();
        let left = StdioBackend::new(machine("box"));
        until("the busy engine", || {
            matches!(left.status(), LinkStatus::Fatal { .. })
        });
        let serves = || calls().matches("serve --stdio").count();
        let before = serves();
        left.stop_service();
        left.shutdown();
        until("the service", || !dir.join("service").exists());
        thread::sleep(Duration::from_millis(1500));
        assert_eq!(serves(), before);
        assert_eq!(left.status(), LinkStatus::Stopped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_line_without_an_end_stops_the_reader() {
        let mut endless = BufReader::new(std::io::repeat(b'x'));
        assert_eq!(read_line(&mut endless), None);
        let mut two = BufReader::new(&b"one\r\ntwo"[..]);
        assert_eq!(read_line(&mut two).as_deref(), Some("one"));
        assert_eq!(read_line(&mut two).as_deref(), Some("two"));
        assert_eq!(read_line(&mut two), None);
    }
}
