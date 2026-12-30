//! rclone binary wrapper (port of `RcloneClient.swift`; Go `internal/rclone`).
//!
//! Every process spawn goes through an [`RcloneRunner`]; [`ProcessRunner`] is
//! the real one and tests inject [`super::testing::FakeRunner`].

use super::jobs::{Job, Jobs};
use super::places::{self, Use};
use super::recovery::{self, Marker, ShortFile, Window, hex};
use super::stats::{
    FileTransferTracker, MAX_TRACKED_FILES, ingest_json_log_line, parse_json_stats_line,
    parse_stats_line, truncate_string, unix_now, update_stage,
};
use super::{
    CancellationToken, FileEntry, ProcessOutput, ProfileFlags, ProgressFn, QuotaInfo, RcloneAction,
    RcloneError, RcloneRunner, Remote, StreamKind, SyncClient, SyncConfig, SyncFailedError,
    SyncResult, SyncStats,
};
use crate::logger::Logger;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Output of [`RcloneClient::run_raw`] (Swift `ProcessResult`).
pub type ProcessResult = ProcessOutput;

// ---- Real process runner ---------------------------------------------------

/// Spawns the real rclone binary. stdin is always `/dev/null`; the
/// environment is inherited unchanged.
#[derive(Debug, Clone)]
pub struct ProcessRunner {
    binary: String,
}

impl ProcessRunner {
    pub fn new(binary: &str) -> ProcessRunner {
        ProcessRunner {
            binary: binary.to_string(),
        }
    }
}

fn exit_code_of(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    // Like Foundation's terminationStatus: signal number when signalled.
    status.code().or_else(|| status.signal()).unwrap_or(-1)
}

/// Read `r` splitting on `\n`, delivering each line (and a trailing partial
/// line) to `f`. Invalid UTF-8 is replaced, not dropped.
fn pump_lines(r: impl Read, mut f: impl FnMut(&str)) {
    let mut br = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match br.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                }
                f(&String::from_utf8_lossy(&buf));
            }
        }
    }
}

impl RcloneRunner for ProcessRunner {
    fn digest_stdout(
        &self,
        args: &[String],
        token: Option<&CancellationToken>,
        on_stderr: &(dyn Fn(&str) + Sync),
    ) -> std::io::Result<(i32, String)> {
        let hash = Mutex::new(Sha256::new());
        let read = |mut out: ChildStdout| {
            let mut buf = [0; 64 * 1024];
            // A read that fails leaves a shorter content: never a false match
            // with a complete one, and rclone then exits with an error.
            while let Ok(n @ 1..) = out.read(&mut buf) {
                hash.lock().update(&buf[..n]);
            }
        };
        let code = self.stream(args, &[], token, &read, on_stderr)?;
        Ok((code, hex(&hash.into_inner().finalize())))
    }

    fn binary(&self) -> String {
        self.binary.clone()
    }

    fn run(&self, args: &[String]) -> std::io::Result<ProcessOutput> {
        self.run_with_env(args, &[])
    }

    fn run_with_env(
        &self,
        args: &[String],
        env: &[(String, String)],
    ) -> std::io::Result<ProcessOutput> {
        let out = Command::new(&self.binary)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .output()?;
        Ok(ProcessOutput {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            exit_code: exit_code_of(out.status),
        })
    }

    fn run_until(
        &self,
        args: &[String],
        env: &[(String, String)],
        token: &CancellationToken,
    ) -> std::io::Result<ProcessOutput> {
        let stdout = Mutex::new(Vec::new());
        let stderr = Mutex::new(String::new());
        let read = |mut out: ChildStdout| {
            // A read that fails leaves a short answer and a non-zero exit.
            let _ = out.read_to_end(&mut stdout.lock());
        };
        let on_stderr = |line: &str| {
            let mut all = stderr.lock();
            all.push_str(line);
            all.push('\n');
        };
        let exit_code = self.stream(args, env, Some(token), &read, &on_stderr)?;
        Ok(ProcessOutput {
            stdout: String::from_utf8_lossy(&stdout.into_inner()).into_owned(),
            stderr: stderr.into_inner(),
            exit_code,
        })
    }

    fn run_streaming(
        &self,
        args: &[String],
        token: Option<&CancellationToken>,
        on_line: &(dyn Fn(StreamKind, &str) + Sync),
    ) -> std::io::Result<i32> {
        self.stream(
            args,
            &[],
            token,
            &|o| pump_lines(o, |l| on_line(StreamKind::Stdout, l)),
            &|l| on_line(StreamKind::Stderr, l),
        )
    }
}

impl ProcessRunner {
    fn stream(
        &self,
        args: &[String],
        env: &[(String, String)],
        token: Option<&CancellationToken>,
        read_stdout: &(dyn Fn(ChildStdout) + Sync),
        on_stderr: &(dyn Fn(&str) + Sync),
    ) -> std::io::Result<i32> {
        let mut child = Command::new(&self.binary)
            .args(args)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // pid is cleared (under the lock) as soon as the child is reaped so a
        // late cancel can never signal a recycled pid.
        let live_pid: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(Some(child.id() as i32)));
        if let Some(t) = token {
            let lp = live_pid.clone();
            t.on_terminate(move || {
                if let Some(pid) = *lp.lock() {
                    // SAFETY: plain kill(2) on a child we have not yet reaped.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
            });
        }

        std::thread::scope(|sc| {
            if let Some(o) = stdout {
                sc.spawn(move || read_stdout(o));
            }
            if let Some(e) = stderr {
                sc.spawn(move || pump_lines(e, on_stderr));
            }
        });

        // Reap without ever holding the pid slot across a blocking wait.
        let status = loop {
            let mut slot = live_pid.lock();
            match child.try_wait() {
                Ok(Some(st)) => {
                    *slot = None;
                    break Ok(st);
                }
                Ok(None) => {}
                Err(e) => {
                    *slot = None;
                    break Err(e);
                }
            }
            drop(slot);
            std::thread::sleep(Duration::from_millis(2));
        };
        if let Some(t) = token {
            t.clear_terminate();
        }
        status.map(exit_code_of)
    }
}

// ---- Binary resolution -----------------------------------------------------

fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Search `name` in the `:`-separated `path_env` (empty components skipped).
pub fn look_path_in(name: &str, path_env: &str) -> Option<String> {
    path_env
        .split(':')
        .filter(|d| !d.is_empty())
        .map(|d| format!("{d}/{name}"))
        .find(|p| is_executable_file(Path::new(p)))
}

/// rclone shipped next to `exe`: for a `.app` bundle
/// (`<App>.app/Contents/MacOS/<exe>`) `Contents/Resources/rclone` then
/// `Contents/MacOS/rclone`, otherwise `<exe dir>/rclone`.
pub fn bundled_binary_for(exe: &Path) -> Option<String> {
    let dir = exe.parent()?;
    let mut candidates: Vec<PathBuf> = Vec::new();
    if dir.file_name().is_some_and(|n| n == "MacOS")
        && let Some(contents) = dir.parent()
        && contents.file_name().is_some_and(|n| n == "Contents")
    {
        candidates.push(contents.join("Resources").join("rclone"));
    }
    candidates.push(dir.join("rclone"));
    candidates
        .into_iter()
        .find(|p| is_executable_file(p))
        .map(|p| p.to_string_lossy().into_owned())
}

/// Pure binary resolution (explicit `path_env` / `exe` for tests).
pub fn resolve_binary_with(
    path: Option<&str>,
    path_env: &str,
    exe: Option<&Path>,
) -> Result<String, RcloneError> {
    match path {
        None | Some("") => {
            // No override: bundled rclone first, PATH as dev fallback.
            if let Some(p) = exe.and_then(bundled_binary_for) {
                return Ok(p);
            }
            look_path_in("rclone", path_env)
                .ok_or_else(|| RcloneError::BinaryNotFound("rclone".into()))
        }
        Some(p) => {
            if let Some(found) = look_path_in(p, path_env) {
                return Ok(found);
            }
            if is_executable_file(Path::new(p)) {
                return Ok(p.to_string());
            }
            Err(RcloneError::BinaryNotFound(p.to_string()))
        }
    }
}

// ---- Client ----------------------------------------------------------------

fn sv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// What `rclone obscure` prints: AES-256-CTR with the key rclone publishes, so
/// it only hides a password from a glance.
fn obscure(plain: &str) -> String {
    use aes_gcm::aes::Aes256;
    use aes_gcm::aes::cipher::{BlockCipherEncrypt, KeyInit};
    use base64::Engine;
    const KEY: [u8; 32] = [
        0x9c, 0x93, 0x5b, 0x48, 0x73, 0x0a, 0x55, 0x4d, 0x6b, 0xfd, 0x7c, 0x63, 0xc8, 0x86, 0xa9,
        0x2b, 0xd3, 0x90, 0x19, 0x8e, 0xb8, 0x12, 0x8a, 0xfb, 0xf4, 0xde, 0x16, 0x2b, 0x8b, 0x95,
        0xf6, 0x38,
    ];
    let cipher = Aes256::new(&KEY.into());
    let iv: [u8; 16] = rand::random();
    let mut out = iv.to_vec();
    for (i, chunk) in plain.as_bytes().chunks(16).enumerate() {
        let counter = u128::from_be_bytes(iv).wrapping_add(i as u128);
        let mut block = counter.to_be_bytes().into();
        cipher.encrypt_block(&mut block);
        out.extend(chunk.iter().zip(block.iter()).map(|(a, b)| a ^ b));
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
}

fn run_failed(command: &str, stderr: &str) -> RcloneError {
    RcloneError::RunFailed {
        command: command.to_string(),
        stderr: stderr.to_string(),
    }
}

fn json_i64(v: &Value, key: &str) -> i64 {
    v.get(key)
        .and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

fn json_str(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Tolerant `lsjson` decode: missing/null keys default; non-array → empty.
fn parse_file_entries(s: &str) -> Vec<FileEntry> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(s) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|v| v.is_object())
        .map(|v| FileEntry {
            name: json_str(v, "Name"),
            size: json_i64(v, "Size"),
            mime_type: json_str(v, "MimeType"),
            is_dir: v.get("IsDir").and_then(Value::as_bool).unwrap_or(false),
            mod_time: json_str(v, "ModTime"),
            path: json_str(v, "Path"),
            id: json_str(v, "ID"),
        })
        .collect()
}

/// How long a command someone waits on may take: the window gives up on a
/// request after 25 s.
const ANSWER_LIMIT: Duration = Duration::from_secs(20);
/// A listing of a whole tree.
const TREE_LIMIT: Duration = Duration::from_secs(60);
/// A pending-files listing is only a preview.
const SEED_LIMIT: Duration = Duration::from_secs(20);
/// How long closing a client waits for its commands.
const CLOSE_LIMIT: Duration = Duration::from_secs(30);

/// Give up on a dead server in seconds, not after rclone's many retries.
fn network_limits() -> Vec<(String, String)> {
    [
        ("RCLONE_CONTIMEOUT", "10s"),
        ("RCLONE_TIMEOUT", "15s"),
        ("RCLONE_RETRIES", "1"),
        ("RCLONE_LOW_LEVEL_RETRIES", "1"),
    ]
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .to_vec()
}

/// Whether a command changes the config or files on a remote.
fn is_write(args: &[String]) -> bool {
    let word = |i: usize| args.get(i).map(String::as_str);
    matches!(word(0), Some("mkdir" | "purge" | "deletefile"))
        || (word(0) == Some("config") && matches!(word(1), Some("create" | "update" | "delete")))
}

/// Run a command that must end: cancelled after `limit`, or when `stop` says so.
fn run_watched(
    args: &[String],
    limit: Option<Duration>,
    stop: &(dyn Fn() -> bool + Sync),
    run: impl FnOnce(&CancellationToken) -> std::io::Result<ProcessOutput> + Send,
) -> std::io::Result<ProcessOutput> {
    let token = CancellationToken::new();
    let started = Instant::now();
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::scope(|sc| {
        let child = token.clone();
        sc.spawn(move || {
            let _ = tx.send(run(&child));
        });
        let mut late = false;
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(res) if late => {
                    let secs = limit.unwrap_or_default().as_secs();
                    let what = args.first().map_or("", String::as_str);
                    return res.and_then(|_| {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("no answer in {secs} s to \"{what}\""),
                        ))
                    });
                }
                Ok(res) => return res,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    return Err(std::io::Error::other("rclone runner thread died"));
                }
            }
            if !token.is_cancelled() {
                late = limit.is_some_and(|l| started.elapsed() >= l);
                if late || stop() {
                    token.cancel();
                }
            }
        }
    })
}

fn checked(args: &[String], out: std::io::Result<ProcessOutput>) -> Result<String, RcloneError> {
    let joined = args.join(" ");
    let out = out.map_err(|e| run_failed(&joined, &e.to_string()))?;
    if out.exit_code != 0 {
        let (e, o) = (out.stderr.trim(), out.stdout.trim());
        let msg = if e.is_empty() { o } else { e };
        return Err(run_failed(&joined, &truncate_string(msg, 500)));
    }
    Ok(out.stdout)
}

/// Recursive files-only listing, stopped as soon as `limit` files are in, after
/// `time`, or when `token` is cancelled.
fn list_tree(
    runner: &dyn RcloneRunner,
    config_path: &str,
    remote_path: &str,
    limit: usize,
    time: Duration,
    token: &CancellationToken,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<FileEntry>, RcloneError> {
    let p = remote_path.trim();
    if p.is_empty() || !(p.contains(':') || p.starts_with('/')) {
        return Ok(Vec::new());
    }
    let args = sv(&[
        "--log-level",
        "ERROR",
        "lsjson",
        p,
        "--config",
        config_path,
        "--recursive",
        "--files-only",
    ]);
    let found = Mutex::new(Vec::new());
    let stderr = Mutex::new(String::new());
    let on_line = |kind: StreamKind, line: &str| match kind {
        // rclone prints one entry per line, inside brackets.
        StreamKind::Stdout => {
            let line = line.trim().trim_end_matches(',');
            let line = line.strip_prefix('[').unwrap_or(line);
            let line = line.strip_suffix(']').unwrap_or(line);
            let mut all = found.lock();
            all.extend(parse_file_entries(&format!("[{line}]")));
            if all.len() >= limit {
                token.cancel();
            }
        }
        StreamKind::Stderr => {
            let mut all = stderr.lock();
            all.push_str(line);
            all.push('\n');
        }
    };
    let mut late = false;
    let code = {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let started = Instant::now();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let _ = tx.send(runner.run_streaming(&args, Some(token), &on_line));
            });
            loop {
                if let Ok(code) = rx.recv_timeout(Duration::from_millis(20)) {
                    break code;
                }
                if !token.is_cancelled() {
                    late = started.elapsed() >= time;
                    if late || stop() {
                        token.cancel();
                    }
                }
            }
        })
    };
    let joined = args.join(" ");
    let code = code.map_err(|e| run_failed(&joined, &e.to_string()))?;
    let mut found = found.into_inner();
    let full = found.len() >= limit;
    if late {
        let secs = time.as_secs();
        return Err(run_failed(&joined, &format!("no answer in {secs} s")));
    }
    if !full && code != 0 {
        return Err(run_failed(
            &joined,
            &truncate_string(stderr.into_inner().trim(), 500),
        ));
    }
    found.truncate(limit);
    Ok(found)
}

pub struct RcloneClient {
    runner: Arc<dyn RcloneRunner>,
    pub binary: String,
    pub config_path: String,
    log: Logger,
    stall_limit: Duration,
    jobs: Jobs,
    answer_limit: Duration,
}

/// A run that moves, checks and lists nothing for this long is stopped, so a
/// lost network cannot hang it until someone presses Stop.
const STALL_LIMIT: Duration = Duration::from_secs(300);
/// 5 min doubled six times is a little over 5 hours.
const MAX_DOUBLINGS: u32 = 6;

struct SyncState {
    stats: SyncStats,
    tracker: FileTransferTracker,
    stderr_buf: String,
}

/// How two sides differ after an unfinished run.
struct Compared {
    cut: Vec<ShortFile>,
    /// Edited while the unclean run was going: neither copy may be dropped.
    both: Vec<ShortFile>,
    only_from: Vec<String>,
}

/// rclone's own limit for a two-way run, in percent of the files.
const TWO_WAY_MAX_DELETE: i64 = 50;

/// The window offers to run it anyway when a run fails with exactly this.
pub const EMPTY_SOURCE: &str = "The source folder is empty, so this run would delete everything in the destination. Nothing was changed.";
const NO_SOURCE: &str = "The source folder was not found. Nothing was changed. If it is on another disk or a server, connect it, then run again.";
const UNREADABLE: &str = "Nothing was changed: a folder could not be read.";
const SAME_FOLDER: &str = "The two folders are the same, or one is inside the other. Nothing was changed. Choose two separate folders.";

fn refused(message: String) -> SyncFailedError {
    SyncFailedError {
        result: SyncResult::default(),
        message,
        cancelled: false,
    }
}

fn stopped_run() -> SyncFailedError {
    SyncFailedError {
        cancelled: true,
        ..refused("cancelled".into())
    }
}

/// The end of rclone's last line, which holds the cause: what comes before the
/// last quoted name says which command and address it was.
fn why(stderr: &str) -> &str {
    let line = stderr.trim().lines().last().unwrap_or("");
    let cause = line.rsplit("\": ").next().unwrap_or(line);
    let cause = cause.split_once("CRITICAL: ").map_or(cause, |x| x.1);
    cause.split_once("ERROR : ").map_or(cause, |x| x.1).trim()
}

fn is_no_folder(e: &RcloneError) -> bool {
    e.to_string().contains("directory not found")
}

/// Shown when a run cannot tell which files an interrupted run cut short.
const HOLD_REFUSED: &str = "Nothing was changed: an interrupted run may have left incomplete files on the side being copied from, and they could not be compared. Check the connection, then try again.";

/// Shown in History and on the flow; the window translates it.
const RESYNC_REFUSED: &str = "Re-sync was not run: an interrupted run may have left incomplete files in the \"From\" folder, and they could not be repaired. Check the connection, then try again.";

fn both_notice(copies: &[String]) -> String {
    if copies.is_empty() {
        return String::new();
    }
    let names = copies.iter().map(String::as_str).collect();
    recovery::kept_notice(names, recovery::KEPT_BOTH)
}

/// One sentence and its files per line.
fn join_notices(a: String, b: String) -> String {
    [a, b]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

impl RcloneClient {
    /// Resolve the binary (see [`RcloneClient::resolve_binary`]) and wrap a [`ProcessRunner`].
    pub fn new(
        binary_path: Option<&str>,
        config_path: &str,
        log: &Logger,
    ) -> Result<RcloneClient, RcloneError> {
        let bin = Self::resolve_binary(binary_path)?;
        Ok(Self::with_runner(
            Arc::new(ProcessRunner::new(&bin)),
            config_path,
            log,
        ))
    }

    pub fn with_runner(
        runner: Arc<dyn RcloneRunner>,
        config_path: &str,
        log: &Logger,
    ) -> RcloneClient {
        RcloneClient {
            binary: runner.binary(),
            runner,
            config_path: config_path.to_string(),
            log: log.clone(),
            stall_limit: std::env::var("GN_DRIVE_STALL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .map_or(STALL_LIMIT, Duration::from_secs),
            jobs: Jobs::default(),
            answer_limit: ANSWER_LIMIT,
        }
    }

    /// Time allowed for a command someone waits on (tests).
    pub fn set_answer_limit(&mut self, limit: Duration) {
        self.answer_limit = limit;
    }

    /// Stop the commands that only read, wait for the ones that write, and
    /// refuse new ones. Call before the config is encrypted.
    pub fn close(&self) {
        if !self.jobs.close(CLOSE_LIMIT) {
            self.log.warn("rclone: a command did not end in time", &[]);
        }
    }

    /// [`Self::close`] without waiting, for a signal handler.
    pub fn stop_commands(&self) {
        self.jobs.stop();
    }

    /// Whether a command that changes the config or a remote is running.
    pub fn is_writing(&self) -> bool {
        self.jobs.writing()
    }

    /// Count several commands as one write, so a lock cannot come between them.
    pub(crate) fn hold_config(&self) -> Result<Job<'_>, RcloneError> {
        self.jobs.enter(true).ok_or(RcloneError::Cancelled)
    }

    /// Every command that is not a sync goes through here.
    fn command(&self, args: &[String], env: &[(String, String)]) -> std::io::Result<ProcessOutput> {
        let write = is_write(args);
        let _job = self.jobs.enter(write).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Interrupted, "the app is locking")
        })?;
        let mut env = env.to_vec();
        let asked = args
            .iter()
            .find(|a| matches!(a.as_str(), "lsd" | "about" | "lsjson"));
        if asked.is_some() {
            env.extend(network_limits());
        }
        // A write is not cut short: it may be half done.
        let limit = (!write).then_some(self.answer_limit);
        let stop = || !write && self.jobs.closed();
        run_watched(args, limit, &stop, |token| {
            self.runner.run_until(args, &env, token)
        })
    }

    /// rclone shipped with the running executable (bundled build wins over PATH).
    pub fn set_stall_limit(&mut self, limit: Duration) {
        self.stall_limit = limit;
    }

    pub fn bundled_binary() -> Option<String> {
        std::env::current_exe()
            .ok()
            .and_then(|e| bundled_binary_for(&e))
    }

    /// Bundled rclone first, then `PATH` (no explicit path); an explicit path is
    /// looked up on `PATH` by name, else must itself be an executable file.
    pub fn resolve_binary(path: Option<&str>) -> Result<String, RcloneError> {
        let path_env = std::env::var("PATH").unwrap_or_default();
        let exe = std::env::current_exe().ok();
        resolve_binary_with(path, &path_env, exe.as_deref())
    }

    fn run(&self, args: &[String]) -> Result<String, RcloneError> {
        checked(args, self.command(args, &[]))
    }

    pub fn version(&self) -> Result<String, RcloneError> {
        let out = self.run(&sv(&["version"]))?;
        Ok(out.split('\n').next().unwrap_or("").trim().to_string())
    }

    /// Run rclone and capture both streams without failing on a non-zero exit.
    pub fn run_raw(&self, args: &[String]) -> Result<ProcessResult, RcloneError> {
        self.command(args, &[])
            .map_err(|e| run_failed(&args.join(" "), &e.to_string()))
    }

    /// `rclone config providers` — the backend schema array (PascalCase).
    pub fn providers(&self) -> Result<Vec<Map<String, Value>>, RcloneError> {
        let res = self.run_raw(&sv(&["config", "providers", "--config", &self.config_path]))?;
        if res.exit_code != 0 {
            let msg = res.stderr.trim();
            let msg = if msg.is_empty() {
                res.stdout.as_str()
            } else {
                msg
            };
            return Err(run_failed("config providers", &truncate_string(msg, 500)));
        }
        match serde_json::from_str::<Value>(&res.stdout) {
            Ok(Value::Array(a)) if a.iter().all(Value::is_object) => Ok(a
                .into_iter()
                .filter_map(|v| {
                    if let Value::Object(m) = v {
                        Some(m)
                    } else {
                        None
                    }
                })
                .collect()),
            _ => Err(run_failed("config providers", "invalid JSON output")),
        }
    }

    /// `rclone config create … --non-interactive --obscure`; returns the raw
    /// question JSON (stdout) so the caller can detect OAuth/required options.
    pub fn create_remote_non_interactive(
        &self,
        name: &str,
        r#type: &str,
        config_kvs: &[String],
    ) -> Result<ProcessResult, RcloneError> {
        let mut args = sv(&["config", "create", name, r#type]);
        args.extend(config_kvs.iter().cloned());
        args.extend(sv(&[
            "--non-interactive",
            "--obscure",
            "--config",
            &self.config_path,
        ]));
        self.run_raw(&args)
    }

    /// Create a remote without a credential in a command argument, where every
    /// user of the Mac can read it: rclone's secret options go straight into
    /// the config file (obscured, as rclone would), and rclone adds the rest.
    pub fn create_remote_privately(
        &self,
        name: &str,
        r#type: &str,
        config_kvs: &[String],
    ) -> Result<ProcessResult, RcloneError> {
        self.create_remote_for_wizard(name, r#type, config_kvs)
            .map(|(res, _)| res)
    }

    /// [`Self::create_remote_privately`], also returning the pairs that are not
    /// secret: only those may go to [`Self::continue_remote_create`].
    pub(crate) fn create_remote_for_wizard(
        &self,
        name: &str,
        r#type: &str,
        config_kvs: &[String],
    ) -> Result<(ProcessResult, Vec<String>), RcloneError> {
        let as_it_is = |open: Vec<String>| {
            self.create_remote_non_interactive(name, r#type, &open)
                .map(|res| (res, open))
        };
        if config_kvs.is_empty() {
            return as_it_is(Vec::new());
        }
        let providers = self.providers()?;
        let options: Vec<&Value> = providers
            .iter()
            .filter(|p| p.get("Name").and_then(Value::as_str) == Some(r#type))
            .filter_map(|p| p.get("Options").and_then(Value::as_array))
            .flatten()
            .collect();
        let mut open = Vec::new();
        let mut section = format!("[{name}]\ntype = {type}\n");
        for kv in config_kvs {
            let (key, value) = kv.split_once('=').unwrap_or((kv, ""));
            let mut known = options
                .iter()
                .filter(|o| o.get("Name").and_then(Value::as_str) == Some(key))
                .peekable();
            let unknown = known.peek().is_none();
            let (mut password, mut sensitive) = (false, false);
            for o in known {
                password |= o.get("IsPassword") == Some(&Value::Bool(true));
                sensitive |= o.get("Sensitive") == Some(&Value::Bool(true));
            }
            if !(unknown || password || sensitive) {
                open.push(kv.clone());
                continue;
            }
            let value = if password {
                obscure(value)
            } else {
                value.to_string()
            };
            if value.contains(char::is_control) || key.contains(['\n', '\r', '=', ':']) {
                return Err(run_failed("config create", "an option has a line break"));
            }
            // In back quotes rclone takes a value as it is.
            let quote = if value.contains('`') { "" } else { "`" };
            section.push_str(&format!("{key} = {quote}{value}{quote}\n"));
        }
        if open.len() == config_kvs.len() {
            return as_it_is(open);
        }
        self.add_section(name, r#type, &section)?;
        let mut args = sv(&["config", "update", name]);
        args.extend(open.iter().cloned());
        args.extend(sv(&[
            "--non-interactive",
            "--obscure",
            "--config",
            &self.config_path,
        ]));
        let res = self.run_raw(&args).inspect_err(|_| {
            let _ = self.delete_remote(name);
        })?;
        // The section written above is new, so it is ours to take away.
        if res.exit_code != 0 {
            let _ = self.delete_remote(name);
        }
        Ok((res, open))
    }

    fn add_section(&self, name: &str, r#type: &str, section: &str) -> Result<(), RcloneError> {
        let refuse = |why: &str| Err(run_failed("config create", why));
        let fits = |c: char| c.is_alphanumeric() || "_.+@- ".contains(c);
        if name.trim() != name || name.starts_with('-') || !name.chars().all(fits) {
            return refuse("the name has characters rclone does not allow");
        }
        // "google cloud storage" and "google photos" have spaces.
        if !r#type
            .chars()
            .all(|c| c.is_alphanumeric() || "_- ".contains(c))
        {
            return refuse("unknown type");
        }
        let path = Path::new(&self.config_path);
        let mut text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return refuse(&e.to_string()),
        };
        if text.contains("RCLONE_ENCRYPT_V") {
            return refuse("the rclone config has a password of its own");
        }
        if text.lines().any(|l| l.trim() == format!("[{name}]")) {
            return refuse("the account already exists");
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(section);
        crate::crypto::write_atomic_0600(path, text.as_bytes()).or_else(|e| refuse(&e.to_string()))
    }

    /// Continue the config wizard from a prior `State` with one answer. The
    /// answer can be a sign-in token, so it is not an argument.
    pub fn continue_remote_create(
        &self,
        name: &str,
        r#type: &str,
        state: &str,
        result: &str,
        config_kvs: &[String],
    ) -> Result<ProcessResult, RcloneError> {
        let mut args = sv(&["config", "create", name, r#type]);
        args.extend(config_kvs.iter().cloned());
        args.extend(sv(&[
            "--continue",
            "--state",
            state,
            "--non-interactive",
            "--obscure",
            "--config",
            &self.config_path,
        ]));
        // rclone reads every flag from RCLONE_<FLAG> too.
        self.command(&args, &[("RCLONE_RESULT".into(), result.into())])
            .map_err(|e| run_failed(&args.join(" "), &e.to_string()))
    }

    // ---- File ops ----

    /// One-level listing (`remote:path` or absolute local path).
    pub fn list_files(&self, remote_path: &str) -> Result<Vec<FileEntry>, RcloneError> {
        let p = remote_path.trim();
        if p.is_empty() {
            return Err(run_failed("lsjson", "path is required"));
        }
        if !(p.contains(':') || p.starts_with('/')) {
            return Err(run_failed("lsjson", "path must be absolute or remote:path"));
        }
        let out = self.run(&sv(&[
            "--log-level",
            "ERROR",
            "lsjson",
            p,
            "--config",
            &self.config_path,
            "--max-depth",
            "1",
        ]))?;
        Ok(parse_file_entries(out.trim()))
    }

    /// Recursive files-only listing (≤ `limit`) for the Pending tab seed.
    /// Pass [`MAX_TRACKED_FILES`] for the Swift default.
    pub fn list_files_for_pending(
        &self,
        remote_path: &str,
        limit: usize,
    ) -> Result<Vec<FileEntry>, RcloneError> {
        let _job = self.jobs.enter(false).ok_or(RcloneError::Cancelled)?;
        list_tree(
            self.runner.as_ref(),
            &self.config_path,
            remote_path,
            limit,
            TREE_LIMIT,
            &CancellationToken::new(),
            &|| self.jobs.closed(),
        )
    }

    pub fn mkdir(&self, remote_path: &str) -> Result<(), RcloneError> {
        self.run(&sv(&["mkdir", remote_path, "--config", &self.config_path]))
            .map(drop)
    }

    pub fn purge(&self, remote_path: &str) -> Result<(), RcloneError> {
        self.run(&sv(&["purge", remote_path, "--config", &self.config_path]))
            .map(drop)
    }

    pub fn delete_file(&self, remote_path: &str) -> Result<(), RcloneError> {
        self.run(&sv(&[
            "deletefile",
            remote_path,
            "--config",
            &self.config_path,
        ]))
        .map(drop)
    }

    pub fn about(&self, remote_name: &str) -> Result<QuotaInfo, RcloneError> {
        let out = self.run(&sv(&[
            "about",
            &format!("{remote_name}:"),
            "--config",
            &self.config_path,
            "--json",
        ]))?;
        match serde_json::from_str::<Value>(&out) {
            Ok(v @ Value::Object(_)) => Ok(QuotaInfo {
                used: json_i64(&v, "used"),
                total: json_i64(&v, "total"),
                free: json_i64(&v, "free"),
            }),
            _ => Err(run_failed("about", "parse error")),
        }
    }

    // ---- Remotes CRUD ----

    pub fn list_remotes(&self) -> Result<Vec<Remote>, RcloneError> {
        let out = match self.run(&sv(&["listremotes", "--config", &self.config_path])) {
            Ok(o) => o,
            Err(RcloneError::RunFailed { command, stderr }) => {
                // Empty/missing config exits non-zero with usage text.
                if stderr.contains("Usage:") || stderr.contains("Available commands:") {
                    return Ok(Vec::new());
                }
                return Err(RcloneError::RunFailed { command, stderr });
            }
            Err(e) => return Err(e),
        };
        let types = self.remote_types_from_dump();
        Ok(out
            .split('\n')
            .filter_map(|line| {
                let name = line.trim();
                let n = name.strip_suffix(':').unwrap_or(name);
                (!n.is_empty()).then(|| Remote {
                    name: n.to_string(),
                    r#type: types.get(n).cloned().unwrap_or_default(),
                    description: String::new(),
                })
            })
            .collect())
    }

    fn remote_types_from_dump(&self) -> std::collections::HashMap<String, String> {
        let mut map = std::collections::HashMap::new();
        let Ok(out) = self.run(&sv(&["config", "dump", "--config", &self.config_path])) else {
            return map;
        };
        let Ok(Value::Object(dump)) = serde_json::from_str::<Value>(&out) else {
            return map;
        };
        for (name, section) in dump {
            if let Some(t) = section.get("type").and_then(Value::as_str) {
                map.insert(name, t.to_string());
            }
        }
        map
    }

    /// Create then probe (`lsd`); deletes the remote if the probe fails.
    pub fn create_remote_verified(
        &self,
        name: &str,
        r#type: &str,
        config_kvs: &[String],
    ) -> Result<(), RcloneError> {
        let _write = self.hold_config()?;
        // Non-interactive: a sign-in type gets a question back, never a browser.
        let res = self.create_remote_privately(name, r#type, config_kvs)?;
        if res.exit_code != 0 {
            return Err(run_failed("config create", &res.stderr));
        }
        if let Err(e) = self.test_remote(name) {
            let _ = self.delete_remote(name);
            return Err(e);
        }
        Ok(())
    }

    pub fn delete_remote(&self, name: &str) -> Result<(), RcloneError> {
        self.run(&sv(&[
            "config",
            "delete",
            name,
            "--config",
            &self.config_path,
        ]))
        .map(drop)
    }

    pub fn test_remote(&self, name: &str) -> Result<(), RcloneError> {
        self.run(&sv(&[
            "lsd",
            &format!("{name}:"),
            "--config",
            &self.config_path,
            "--max-depth",
            "1",
        ]))
        .map(drop)
    }

    // ---- Sync ----

    /// Run the configured action, streaming progress to `on_progress`.
    #[allow(clippy::result_large_err)]
    pub fn sync(
        &self,
        cfg: &SyncConfig,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<SyncResult, SyncFailedError> {
        let fail = |e: RcloneError| SyncFailedError {
            result: SyncResult::default(),
            message: e.to_string(),
            cancelled: false,
        };
        let args = self.build_args(cfg).map_err(fail)?;
        self.log
            .debug("rclone sync", &[("action", cfg.action.as_str())]);
        let (src, dst) = resolve_endpoints(cfg).map_err(fail)?;
        let used = self.folders(cfg, &src, &dst).map_err(refused)?;
        // Until the end of this function: the records below belong to the two
        // places, not to the run, and no other run may write what this one
        // reads or writes.
        let stopped = || token.is_some_and(|t| t.is_cancelled());
        let waiting = || {
            self.log.info(
                "rclone: waiting for another run that uses these folders",
                &[],
            );
            if let Some(tell) = on_progress {
                tell(SyncStats {
                    stage: "waiting".into(),
                    ..Default::default()
                });
            }
        };
        let _held =
            places::hold(&self.config_path, &used, stopped, waiting).map_err(|()| stopped_run())?;
        if matches!(cfg.action, RcloneAction::Bi | RcloneAction::BiResync) {
            return self.bisync(cfg, args, &src, &dst, on_progress, token);
        }
        let Some((from, to)) = recovery::data_direction(cfg, &src, &dst) else {
            return self.execute(&args, on_progress, &pending_seed_path(cfg), token);
        };
        let (args, notice) = self.hold_back(cfg, args, from, to, token)?;
        // Held back, it deletes nothing.
        if args[0] == "sync" && !cfg.allow_empty_source {
            self.refuse_empty_source(cfg, from, to, token)?;
        }
        let mut result = if recovery::guarded_direction(cfg, &src, &dst).is_some() {
            self.guarded(cfg, &args, from, to, on_progress, token)
        } else {
            self.recorded(cfg, &args, from, to, on_progress, token)
        }?;
        result.notice = join_notices(notice, result.notice);
        Ok(result)
    }

    /// The folders a run reads and writes. Refuses the ones no run may use: a
    /// path that depends on where the app was started, the whole disk, and two
    /// sides where one is inside the other in a way rclone does not see.
    fn folders(&self, cfg: &SyncConfig, src: &str, dst: &str) -> Result<Use, String> {
        let at = |path: &str| {
            places::resolve(&self.config_path, path).map_err(|places::Relative(p)| {
                format!(
                    "\"{p}\" is not a whole path. Write it from the first /, then run it again."
                )
            })
        };
        let (a, b) = (at(src)?, at(dst)?);
        if places::whole_disk(&a) || places::whole_disk(&b) {
            return Err(places::WHOLE_DISK.into());
        }
        let profile = cfg.profile.clone().unwrap_or_default();
        let both_kept = matches!(cfg.action, RcloneAction::Copy | RcloneAction::Check);
        // rclone sees nesting that the names show, and allows it when a filter
        // keeps the two apart. It does not check a run that only copies, which
        // is what a push or pull is after a broken run the other way.
        let filtered =
            !recovery::filter_flags(&profile, true).is_empty() && places::nested_by_name(src, dst);
        if !both_kept && places::any_overlap(&a, &b) && !filtered {
            return Err(SAME_FOLDER.into());
        }
        let mut used = Use::default();
        let preview = profile.dry_run;
        match cfg.action {
            _ if preview => used.reads = [a, b].concat(),
            RcloneAction::Check | RcloneAction::DryRun => used.reads = [a, b].concat(),
            RcloneAction::Push | RcloneAction::Copy => (used.reads, used.writes) = (a, b),
            RcloneAction::Pull => (used.reads, used.writes) = (b, a),
            // A move deletes what it has copied.
            RcloneAction::Move | RcloneAction::Bi | RcloneAction::BiResync => {
                used.writes = [a, b].concat();
            }
        }
        if !preview && !profile.backup_dir.is_empty() {
            used.writes
                .extend(at(&profile.backup_dir).unwrap_or_default());
        }
        Ok(used)
    }

    /// A mirror from a folder without files deletes everything on the other
    /// side. That is what an unmounted volume, a lost download or a wrong
    /// folder looks like, so it runs only if the person said so. The delete
    /// limit is a separate rule and holds for a confirmed run too.
    #[allow(clippy::result_large_err)]
    fn refuse_empty_source(
        &self,
        cfg: &SyncConfig,
        from: &str,
        to: &str,
        token: Option<&CancellationToken>,
    ) -> Result<(), SyncFailedError> {
        let profile = cfg.profile.clone().unwrap_or_default();
        let unread = |e: RcloneError| match e {
            RcloneError::Cancelled => stopped_run(),
            RcloneError::RunFailed { stderr, .. } => {
                let why = crate::rpc::error::sanitize(why(&stderr));
                refused(format!("{UNREADABLE} {why}"))
            }
            e => refused(crate::rpc::error::sanitize(&format!("{UNREADABLE} {e}"))),
        };
        // The files the run itself would see.
        let rules = recovery::filter_flags(&profile, true);
        match self.has_files(from, rules.clone(), token) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(e) if is_no_folder(&e) => return Err(refused(NO_SOURCE.into())),
            Err(e) => return Err(unread(e)),
        }
        let rules = if profile.delete_excluded {
            let depth = ProfileFlags {
                max_depth: profile.max_depth,
                ..Default::default()
            };
            recovery::filter_flags(&depth, true)
        } else {
            rules
        };
        match self.has_files(to, rules, token) {
            Ok(false) => Ok(()),
            Ok(true) => Err(refused(EMPTY_SOURCE.into())),
            Err(e) if is_no_folder(&e) => Ok(()),
            Err(e) => Err(unread(e)),
        }
    }

    /// Whether there is a file at any depth. Stops at the first one.
    fn has_files(
        &self,
        path: &str,
        rules: Vec<String>,
        token: Option<&CancellationToken>,
    ) -> Result<bool, RcloneError> {
        let mut args = sv(&["lsf", path, "--recursive", "--files-only"]);
        args.extend(rules);
        args.extend(self.read_flags());
        let enough = CancellationToken::new();
        if let Some(token) = token {
            let enough = enough.clone();
            token.on_terminate(move || enough.cancel());
        }
        let (found, err) = (AtomicBool::new(false), Mutex::new(String::new()));
        let code = self
            .runner
            .run_streaming(&args, Some(&enough), &|kind, line| match kind {
                StreamKind::Stdout if !line.trim().is_empty() => {
                    found.store(true, Ordering::SeqCst);
                    enough.cancel();
                }
                StreamKind::Stdout => {}
                StreamKind::Stderr => {
                    let mut err = err.lock();
                    err.push_str(line);
                    err.push('\n');
                }
            });
        if let Some(token) = token {
            token.clear_terminate();
            if token.is_cancelled() {
                return Err(RcloneError::Cancelled);
            }
        }
        if found.into_inner() {
            return Ok(true);
        }
        match code {
            Ok(0) => Ok(false),
            Ok(_) => Err(run_failed("lsf", &truncate_string(&err.lock(), 500))),
            Err(e) => Err(run_failed("lsf", &e.to_string())),
        }
    }

    /// An interrupted run that wrote into `from` may have left files cut short
    /// there, or never sent some at all. Until it has finished, this run must
    /// not replace the complete copy in `to` with a cut one, nor delete what
    /// only `to` has. Returns the arguments to use and what to tell the person.
    #[allow(clippy::result_large_err)]
    fn hold_back(
        &self,
        cfg: &SyncConfig,
        args: Vec<String>,
        from: &str,
        to: &str,
        token: Option<&CancellationToken>,
    ) -> Result<(Vec<String>, String), SyncFailedError> {
        let record = |kind, a, b| Marker::new(&self.config_path, kind, a, b).is_set();
        let opposite = record("one-way", to, from);
        if !opposite && !record("bisync", from, to) && !record("bisync", to, from) {
            return Ok((args, String::new()));
        }
        let fail = |message: String| SyncFailedError {
            result: SyncResult::default(),
            message,
            cancelled: false,
        };
        let profile = cfg.profile.clone().unwrap_or_default();
        let mut compare = cfg.clone();
        compare.profile = Some(recovery::names_only(&profile));
        let unclean = self.unclean_window(&[
            ("one-way", to, from),
            ("bisync", from, to),
            ("bisync", to, from),
        ]);
        let refused = || {
            self.log
                .warn("rclone: refused, cut files cannot be told apart", &[]);
            fail(HOLD_REFUSED.into())
        };
        let Some(Compared {
            cut,
            both,
            only_from,
        }) = self.find_cut(&compare, to, from, None, Some(unclean), token)?
        else {
            return Err(refused());
        };
        // Before the run: it must not meet the two under one name.
        let mut saved = String::new();
        if !both.is_empty() {
            let marker = Marker::new(&self.config_path, "one-way", to, from);
            let copies = self
                .keep_both(&profile, &marker, to, from, both, None, token)
                .map_err(|e| if e.cancelled { e } else { refused() })?;
            saved = both_notice(&copies);
        }
        // Only these two delete on the target.
        let mirrors = matches!(cfg.action, RcloneAction::Push | RcloneAction::Pull);
        let only_from = if mirrors { only_from } else { Vec::new() };
        if cut.is_empty() && only_from.is_empty() && !profile.delete_excluded {
            return Ok((args, saved));
        }
        let mut careful = profile.clone();
        // Deleting excluded files would delete the very files being kept.
        careful.delete_excluded = false;
        careful.delete_timing.clear();
        if !cut.is_empty() {
            // The profile's own name rules move behind ours.
            careful.includes.clear();
            careful.excludes.clear();
        }
        let mut without = cfg.clone();
        without.profile = Some(careful);
        let mut args = self.build_args(&without).map_err(|e| fail(e.to_string()))?;
        if mirrors {
            args[0] = "copy".to_string();
        }
        if !cut.is_empty() {
            args.extend(recovery::holding_filters(&profile, &cut));
        }
        let kept: Vec<&str> = cut
            .iter()
            .map(|f| f.source.as_str())
            .chain(only_from.iter().map(String::as_str))
            .collect();
        if kept.is_empty() {
            return Ok((args, saved));
        }
        self.log.warn(
            "rclone: keeping files an unfinished run may not have completed",
            &[("count", &kept.len().to_string())],
        );
        let head = match (opposite, cfg.action) {
            (true, RcloneAction::Pull) => recovery::KEPT_AFTER_PUSH,
            (true, _) => recovery::KEPT_AFTER_OPPOSITE,
            (false, _) => recovery::KEPT_AFTER_TWO_WAY,
        };
        Ok((args, join_notices(saved, recovery::kept_notice(kept, head))))
    }

    /// Run a one-way action that needs no repair pass of its own, keeping a
    /// record until it is known to be clean: the opposite direction must not
    /// trust what a cut connection or a killed process left on the target.
    #[allow(clippy::result_large_err)]
    fn recorded(
        &self,
        cfg: &SyncConfig,
        args: &[String],
        from: &str,
        to: &str,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<SyncResult, SyncFailedError> {
        let marker = Marker::new(&self.config_path, "one-way", from, to);
        let since = marker.window().map_or_else(recovery::unix_now, |w| w.since);
        self.record(&marker, since);
        let outcome = self.execute(args, on_progress, &pending_seed_path(cfg), token);
        match &outcome {
            // The advice given while a record exists is to run this again, so
            // a run that finished the job has to end it.
            Ok(r) if !logged_errors(&r.stderr) && self.left_nothing_cut(cfg, from, to, token) => {
                marker.clear();
            }
            _ => {
                let until = Some(recovery::unix_now());
                let _ = marker.set(Window { since, until });
            }
        }
        outcome
    }

    /// Whether a run that ended without an error also completed the files an
    /// earlier one cut short. It did if a cut file cannot exist (a local target
    /// is written under a temporary name) or is not skipped for being newer.
    fn left_nothing_cut(
        &self,
        cfg: &SyncConfig,
        from: &str,
        to: &str,
        token: Option<&CancellationToken>,
    ) -> bool {
        let profile = cfg.profile.clone().unwrap_or_default();
        let skips = matches!(cfg.action, RcloneAction::Push | RcloneAction::Pull)
            || profile.update_mode
            || profile.ignore_existing;
        if !to.contains(':') || !skips {
            return true;
        }
        let mut compare = cfg.clone();
        compare.profile = Some(recovery::names_only(&profile));
        matches!(self.find_cut(&compare, from, to, None, None, token), Ok(Some(c)) if c.cut.is_empty())
    }

    #[allow(clippy::result_large_err)]
    fn bisync(
        &self,
        cfg: &SyncConfig,
        mut args: Vec<String>,
        src: &str,
        dst: &str,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<SyncResult, SyncFailedError> {
        let careful = || {
            self.build_args(&recovery::keep_conflict_losers(cfg))
                .map_err(|e| SyncFailedError {
                    result: SyncResult::default(),
                    message: e.to_string(),
                    cancelled: false,
                })
        };
        let marker = Marker::new(&self.config_path, "bisync", src, dst);
        let mut copies = Vec::new();
        let dry_run = cfg.profile.as_ref().is_some_and(|p| p.dry_run);
        if cfg.action == RcloneAction::BiResync
            && !dry_run
            && self.path1_may_be_cut(&marker, src, dst)
        {
            copies = self.repair_path1(cfg, &marker, src, dst, on_progress, token)?;
        }
        // A push or pull between the two that did not finish leaves the same cut
        // files, and the complete copy would be the one deleted.
        let one_way = |a, b| Marker::new(&self.config_path, "one-way", a, b).is_set();
        let after_one_way = one_way(src, dst) || one_way(dst, src);
        if after_one_way {
            args = careful()?;
        }
        if marker.is_set() {
            args = careful()?;
        } else if !dry_run {
            self.record(&marker, recovery::unix_now());
        }
        let seed_path = pending_seed_path(cfg);
        let mut result = match self.execute(&args, on_progress, &seed_path, token) {
            // A lock left by a killed run would block the flow for good.
            Err(e) if !e.cancelled && recovery::remove_dead_lock(&e.result.stderr) => {
                self.log
                    .warn("rclone bisync: removed a dead lock file", &[]);
                self.execute(&careful()?, on_progress, &seed_path, token)
            }
            other => other,
        }?;
        if !dry_run {
            marker.clear();
        }
        result.notice = both_notice(&copies);
        Ok(result)
    }

    /// Whether a run that wrote to path 1 did not finish: this one, the same
    /// pair with its sides swapped, or a push or copy from path 2.
    fn path1_may_be_cut(&self, own: &Marker, path1: &str, path2: &str) -> bool {
        let other = |kind| Marker::new(&self.config_path, kind, path2, path1).is_set();
        own.is_set() || other("bisync") || other("one-way")
    }

    /// A re-sync lets path 1 win. After an unclean run, files cut short there
    /// are sent again from path 2 first; if that cannot be done, nothing runs.
    #[allow(clippy::result_large_err)]
    fn repair_path1(
        &self,
        cfg: &SyncConfig,
        marker: &Marker,
        path1: &str,
        path2: &str,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<Vec<String>, SyncFailedError> {
        // rclone writes local files under a temporary name: none is ever cut.
        if !path1.contains(':') {
            return Ok(Vec::new());
        }
        // What gets replaced is a verified partial copy: nothing to back up.
        let mut cfg = cfg.clone();
        if let Some(p) = &mut cfg.profile {
            p.backup_dir.clear();
            p.suffix.clear();
            // rclone copies over a file it was told to skip on path 2, so a
            // file is looked at even if these rules would skip it on one side.
            p.exclude_if_present.clear();
            p.min_age.clear();
            p.max_age.clear();
            p.min_size.clear();
            p.max_size.clear();
        }
        let unclean = self.unclean_window(&[
            ("bisync", path1, path2),
            ("bisync", path2, path1),
            ("one-way", path2, path1),
        ]);
        let mut copies = Vec::new();
        let sent = self.resend_short_files(
            &cfg,
            marker,
            path2,
            path1,
            None,
            unclean,
            &mut copies,
            on_progress,
            token,
        );
        let why = match sent {
            Ok(true) => return Ok(copies),
            Ok(false) => "the two sides could not be compared".to_string(),
            Err(e) if e.cancelled => return Err(e),
            Err(e) => e.message,
        };
        self.log
            .warn("rclone bisync: re-sync refused", &[("reason", &why)]);
        Err(SyncFailedError {
            result: SyncResult::default(),
            message: RESYNC_REFUSED.into(),
            cancelled: false,
        })
    }

    /// From the earliest start to the latest end of the recorded runs.
    fn unclean_window(&self, records: &[(&str, &str, &str)]) -> Window {
        records
            .iter()
            .filter_map(|(kind, a, b)| Marker::new(&self.config_path, kind, a, b).window())
            .reduce(|x, y| Window {
                since: x.since.min(y.since),
                until: x.until.zip(y.until).map(|(a, b)| a.max(b)),
            })
            // A record a crash left empty says nothing about when.
            .unwrap_or(Window {
                since: 0,
                until: None,
            })
    }

    fn record(&self, marker: &Marker, since: i64) {
        if let Err(e) = marker.set(Window { since, until: None }) {
            self.log.warn_err("rclone: cannot record the run", &e, &[]);
        }
    }

    /// Run a one-way action so that a file cut short is sent again. A marker is
    /// on disk for as long as the run is not known to be clean, so this also
    /// covers a killed process.
    #[allow(clippy::result_large_err)]
    fn guarded(
        &self,
        cfg: &SyncConfig,
        args: &[String],
        from: &str,
        to: &str,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<SyncResult, SyncFailedError> {
        let marker = Marker::new(&self.config_path, "one-way", from, to);
        let copies = RefCell::new(Vec::new());
        let resend = |w| {
            let mut copies = copies.borrow_mut();
            self.resend_short_files(
                cfg,
                &marker,
                from,
                to,
                Some(w),
                w,
                &mut copies,
                on_progress,
                token,
            )
        };
        // An earlier run did not finish cleanly: repair before trusting the
        // target again. What could not be checked or sent stays open.
        // A record with no readable time is still a record.
        let unknown = || Window {
            since: 0,
            until: None,
        };
        let mut open = marker.window().or_else(|| marker.is_set().then(unknown));
        if let Some(window) = open {
            match resend(window) {
                Ok(true) => open = None,
                Ok(false) => {}
                Err(e) if e.cancelled => return Err(e),
                // Do not let one file hold up all the others.
                Err(e) => self
                    .log
                    .warn_err("rclone: incomplete files not sent", &e, &[]),
            }
        }
        let since = open.map_or_else(recovery::unix_now, |w| w.since);
        self.record(&marker, since);
        let mut result = self
            .execute(args, on_progress, &pending_seed_path(cfg), token)
            .inspect_err(|_| {
                let until = Some(recovery::unix_now());
                let _ = marker.set(Window { since, until });
            })?;
        // rclone's own retry skips the short file its first attempt left, and
        // then reports success.
        let clean = if open.is_some() || logged_errors(&result.stderr) {
            let until = Some(recovery::unix_now());
            let _ = marker.set(Window { since, until });
            resend(Window { since, until })?
        } else {
            true
        };
        if clean {
            marker.clear();
        }
        result.notice = both_notice(&copies.borrow());
        Ok(result)
    }

    /// `Ok(false)`: the two sides could not be compared.
    ///
    /// With no `window` (a re-sync) every shorter file counts, however old it
    /// looks: some servers give a cut file the time of its source. Its whole
    /// content is compared then, because the time says nothing about an edit.
    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn resend_short_files(
        &self,
        cfg: &SyncConfig,
        marker: &Marker,
        from: &str,
        to: &str,
        window: Option<Window>,
        unclean: Window,
        copies: &mut Vec<String>,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<bool, SyncFailedError> {
        let Some(Compared { cut, both, .. }) =
            self.find_cut(cfg, from, to, window, Some(unclean), token)?
        else {
            return Ok(false);
        };
        let profile = cfg.profile.clone().unwrap_or_default();
        if !both.is_empty() {
            copies.extend(self.keep_both(&profile, marker, from, to, both, on_progress, token)?);
        }
        if cut.is_empty() {
            return Ok(true);
        }
        self.send_again(&profile, marker, from, to, cut, on_progress, token)
    }

    /// The files on `to` that are cut copies of their source on `from`, and
    /// the files only `from` has.
    /// `Ok(None)`: the two sides could not be compared.
    #[allow(clippy::result_large_err)]
    fn find_cut(
        &self,
        cfg: &SyncConfig,
        from: &str,
        to: &str,
        window: Option<Window>,
        unclean: Option<Window>,
        token: Option<&CancellationToken>,
    ) -> Result<Option<Compared>, SyncFailedError> {
        let profile = cfg.profile.clone().unwrap_or_default();
        let stopped = || SyncFailedError {
            result: SyncResult::default(),
            message: "cancelled".into(),
            cancelled: true,
        };
        let is_stopped = || token.is_some_and(|t| t.is_cancelled());
        let list = |path: &str, source: bool| {
            let mut args = sv(&["lsjson", path, "-R", "--files-only", "--no-mimetype"]);
            args.extend(recovery::filter_flags(&profile, source));
            match self.read(args, token) {
                Ok(out) => Ok(parse_file_entries(&out)),
                // A folder that does not exist yet holds no cut file. A folder
                // inside it that vanished says nothing about the others.
                Err(e) if window.is_none() && self.is_missing(path, &e, token) => Ok(Vec::new()),
                Err(e) => Err(e),
            }
        };
        // A listing that fails (offline, or no target folder yet) is left to the
        // run itself to report.
        let lists = list(to, false).and_then(|t| Ok((t, list(from, true)?)));
        if is_stopped() {
            return Err(stopped());
        }
        let Ok((target, source)) = lists else {
            return Ok(None);
        };
        let mut cut = Vec::new();
        let mut edited = 0;
        let names = recovery::Names {
            nfc: !profile.no_unicode_normalize,
            // What rclone does for a local folder on macOS.
            any_case: window.is_none() && !from.contains(':'),
        };
        let only_from = recovery::missing_from(&source, &target, names);
        // rclone writes local files under a temporary name, and `--immutable`
        // forbids replacing one.
        let unclean = unclean.filter(|_| to.contains(':') && !profile.immutable);
        let mut both = Vec::new();
        if let Some(run) = unclean {
            let local = !from.contains(':');
            for (file, source_size) in recovery::edited_during(&source, &target, run, local, names)
            {
                // The start of the source file, or all of it, loses nothing.
                let ours = file.size <= source_size
                    && match self.is_cut_copy(from, to, &file, true, token) {
                        Ok(ours) => ours,
                        Err(_) if is_stopped() => return Err(stopped()),
                        Err(_) => return Ok(None),
                    };
                if !ours {
                    both.push(file);
                }
            }
        }
        let decided = |f: &ShortFile| both.iter().any(|b| b.target == f.target);
        for file in recovery::short_files(&source, &target, window, names)
            .into_iter()
            .filter(|f| !decided(f))
        {
            let is_cut = self.is_cut_copy(from, to, &file, window.is_none(), token);
            if is_stopped() {
                return Err(stopped());
            }
            match is_cut {
                Ok(true) => cut.push(file),
                Ok(false) => edited += 1,
                Err(_) => return Ok(None),
            }
        }
        if edited > 0 {
            self.log.warn(
                "rclone: shorter target files with other content were left alone",
                &[("count", &edited.to_string())],
            );
        }
        if cut.is_empty() {
            return Ok(Some(Compared {
                cut,
                both,
                only_from,
            }));
        }
        // Comparing can take long. A file changed since then is not ours.
        if window.is_none() {
            let now = list(to, false);
            if is_stopped() {
                return Err(stopped());
            }
            let same = |f: &ShortFile| {
                let find = |l: &[FileEntry]| {
                    let e = l.iter().find(|e| e.path == f.target);
                    e.map(|e| (e.size, e.mod_time.clone()))
                };
                now.as_ref().is_ok_and(|now| find(now) == find(&target))
            };
            if !cut.iter().all(same) {
                return Ok(None);
            }
        }
        Ok(Some(Compared {
            cut,
            both,
            only_from,
        }))
    }

    /// Keep both versions of files edited while a broken run was sending them,
    /// as a two-way conflict does: the other copy gets a name of its own on
    /// both sides, then the edit takes the file's name on both. Returns the
    /// names of the other copies.
    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn keep_both(
        &self,
        profile: &ProfileFlags,
        marker: &Marker,
        source: &str,
        target: &str,
        files: Vec<ShortFile>,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<Vec<String>, SyncFailedError> {
        // To the millisecond: a second run must not write over an earlier copy.
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
        let mut copies = Vec::new();
        for file in files {
            let copy = format!("{}.conflict-{stamp}", file.source);
            let send = |from: &str, to: &str, name: &str, as_name: &str| {
                let one = ShortFile {
                    source: name.to_string(),
                    target: as_name.to_string(),
                    size: 0,
                };
                self.send_again(profile, marker, from, to, vec![one], on_progress, token)
            };
            // In this order the edit is not touched until the other copy is safe.
            send(target, source, &file.target, &copy)?;
            send(source, target, &copy, &copy)?;
            send(source, target, &file.source, &file.target)?;
            copies.push(copy);
        }
        Ok(copies)
    }

    #[allow(clippy::result_large_err, clippy::too_many_arguments)]
    fn send_again(
        &self,
        profile: &ProfileFlags,
        marker: &Marker,
        from: &str,
        to: &str,
        cut: Vec<ShortFile>,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<bool, SyncFailedError> {
        self.log.warn(
            "rclone: sending files again that were left incomplete",
            &[("count", &cut.len().to_string())],
        );
        let mut flags = sv(&[
            "--ignore-times",
            "--config",
            &self.config_path,
            "--stats",
            "1s",
            "--use-json-log",
            "-v",
        ]);
        flags.extend(safety_flags(RcloneAction::Copy, profile));
        flags.extend(Self::profile_to_flags(&recovery::resend_profile(profile)));
        // Names the two sides spell differently cannot go in one list.
        let (listed, renamed): (Vec<_>, Vec<_>) =
            cut.into_iter().partition(|f| f.source == f.target);
        for f in renamed {
            let (from, to) = (
                recovery::join_remote(from, &f.source),
                recovery::join_remote(to, &f.target),
            );
            let mut args = sv(&["copyto", &from, &to]);
            args.extend(flags.iter().cloned());
            self.execute(&args, on_progress, "", token)?;
        }
        if listed.is_empty() {
            return Ok(true);
        }
        let list_file = marker.list_path();
        let names: String = listed.iter().map(|f| format!("{}\n", f.source)).collect();
        if let Err(e) = std::fs::write(&list_file, names) {
            return Err(SyncFailedError {
                result: SyncResult::default(),
                message: format!("cannot list the incomplete files to send again: {e}"),
                cancelled: false,
            });
        }
        let mut args = sv(&[
            "copy",
            from,
            to,
            "--files-from-raw",
            &list_file.to_string_lossy(),
        ]);
        args.extend(flags);
        let outcome = self.execute(&args, on_progress, "", token);
        let _ = std::fs::remove_file(&list_file);
        outcome.map(|_| true)
    }

    /// Whether a listing failed because `path` itself does not exist.
    fn is_missing(&self, path: &str, e: &RcloneError, token: Option<&CancellationToken>) -> bool {
        const MISSING: &str = "directory not found";
        e.to_string().contains(MISSING)
            && self
                .read(sv(&["lsjson", path, "--files-only"]), token)
                .is_err_and(|e| e.to_string().contains(MISSING))
    }

    /// Whether what is on the target is the start of the source file, so
    /// sending the file again loses nothing. Compares the last part, which an
    /// edit that shortens a file moves or changes, and if `whole` the rest too.
    fn is_cut_copy(
        &self,
        from: &str,
        to: &str,
        file: &ShortFile,
        whole: bool,
        token: Option<&CancellationToken>,
    ) -> Result<bool, RcloneError> {
        const SAMPLE: i64 = 1 << 20;
        let size = file.size;
        if size == 0 {
            return Ok(true);
        }
        let same = |offset: i64| {
            let digest = |root: &str, path: &str| {
                let file = recovery::join_remote(root, path);
                let (offset, count) = (offset.to_string(), (size - offset).to_string());
                let args = sv(&["cat", &file, "--offset", &offset, "--count", &count]);
                self.read_digest(args, token)
            };
            match digest(to, &file.target) {
                Ok(have) => Ok(have == digest(from, &file.source)?),
                // An encrypted remote cannot open a block that was cut.
                Err(e)
                    if e.to_string()
                        .contains("failed to authenticate decrypted block") =>
                {
                    Ok(true)
                }
                Err(e) => Err(e),
            }
        };
        let tail = (size - SAMPLE).max(0);
        Ok(same(tail)? && (!whole || tail == 0 || same(0)?))
    }

    /// Output of a read-only command that Stop can interrupt.
    fn read(
        &self,
        mut args: Vec<String>,
        token: Option<&CancellationToken>,
    ) -> Result<String, RcloneError> {
        args.extend(self.read_flags());
        let (out, err) = (Mutex::new(String::new()), Mutex::new(String::new()));
        let code = self
            .runner
            .run_streaming(&args, token, &|kind, line| {
                let mut buf = match kind {
                    StreamKind::Stdout => out.lock(),
                    StreamKind::Stderr => err.lock(),
                };
                buf.push_str(line);
                buf.push('\n');
            })
            .map_err(|e| run_failed(&args[0], &e.to_string()))?;
        if code != 0 {
            return Err(run_failed(&args[0], &truncate_string(&err.lock(), 500)));
        }
        Ok(out.into_inner())
    }

    /// Like [`Self::read`], but only a hash of the exact bytes is kept.
    fn read_digest(
        &self,
        mut args: Vec<String>,
        token: Option<&CancellationToken>,
    ) -> Result<String, RcloneError> {
        args.extend(self.read_flags());
        let err = Mutex::new(String::new());
        let (code, digest) = self
            .runner
            .digest_stdout(&args, token, &|line| {
                let mut buf = err.lock();
                buf.push_str(line);
                buf.push('\n');
            })
            .map_err(|e| run_failed(&args[0], &e.to_string()))?;
        if code != 0 {
            return Err(run_failed(&args[0], &truncate_string(&err.lock(), 500)));
        }
        Ok(digest)
    }

    fn read_flags(&self) -> Vec<String> {
        let mut args = sv(&["--config", &self.config_path, "--log-level", "ERROR"]);
        args.extend(sv(&["--contimeout", "30s", "--timeout", "2m"]));
        args.extend(sv(&["--low-level-retries", "3"]));
        args
    }

    /// Full rclone argument list for `cfg` (without the binary).
    pub fn build_args(&self, cfg: &SyncConfig) -> Result<Vec<String>, RcloneError> {
        let (src, dst) = resolve_endpoints(cfg)?;
        let interval = if cfg.stats_interval.is_empty() {
            "1s"
        } else {
            cfg.stats_interval.as_str()
        };
        let base = sv(&[
            "--config",
            &self.config_path,
            "--stats",
            interval,
            "--use-json-log",
            "-v",
        ]);
        let mut args = match cfg.action {
            RcloneAction::Pull => sv(&["sync", &dst, &src, "--update"]),
            RcloneAction::Push => sv(&["sync", &src, &dst, "--update"]),
            RcloneAction::Bi => sv(&["bisync", &src, &dst]),
            RcloneAction::BiResync => sv(&["bisync", &src, &dst, "--resync", "--force"]),
            RcloneAction::Copy => sv(&["copy", &src, &dst]),
            RcloneAction::Move => sv(&["move", &src, &dst]),
            RcloneAction::Check => sv(&["check", &src, &dst]),
            RcloneAction::DryRun => sv(&["sync", &src, &dst, "--dry-run", "--update"]),
        };
        args.extend(base);
        let mut profile = cfg.profile.clone().unwrap_or_default();
        args.extend(safety_flags(cfg.action, &profile));
        if matches!(cfg.action, RcloneAction::Bi | RcloneAction::BiResync) {
            // Two-way, rclone reads a percentage here and fails above 100. A
            // limit someone set must not allow more than having set none.
            profile.max_delete = profile.max_delete.min(TWO_WAY_MAX_DELETE);
        }
        args.extend(Self::profile_to_flags(&profile));
        Ok(args)
    }

    pub fn profile_to_flags(p: &ProfileFlags) -> Vec<String> {
        let mut f: Vec<String> = Vec::new();
        if !p.bandwidth.is_empty() {
            kv(&mut f, "--bwlimit", &p.bandwidth);
        }
        if p.transfers > 0 {
            kv(&mut f, "--transfers", &p.transfers.to_string());
        }
        if p.checkers > 0 {
            kv(&mut f, "--checkers", &p.checkers.to_string());
        }
        if p.tps_limit > 0.0 {
            // Debug formatting matches Swift's `String(Double)` ("4.0").
            kv(&mut f, "--tpslimit", &format!("{:?}", p.tps_limit));
        }
        if !p.min_age.is_empty() {
            kv(&mut f, "--min-age", &p.min_age);
        }
        if !p.max_age.is_empty() {
            kv(&mut f, "--max-age", &p.max_age);
        }
        if !p.min_size.is_empty() {
            kv(&mut f, "--min-size", &p.min_size);
        }
        if !p.max_size.is_empty() {
            kv(&mut f, "--max-size", &p.max_size);
        }
        if !p.exclude_if_present.is_empty() {
            kv(&mut f, "--exclude-if-present", &p.exclude_if_present);
        }
        if p.max_delete > 0 {
            kv(&mut f, "--max-delete", &p.max_delete.to_string());
        }
        if p.dry_run {
            f.push("--dry-run".to_string());
        }
        if p.no_unicode_normalize {
            f.push("--no-unicode-normalization".to_string());
        }
        for inc in p
            .includes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            kv(&mut f, "--include", inc);
        }
        for exc in p
            .excludes
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            kv(&mut f, "--exclude", exc);
        }
        if !p.filter_from.trim().is_empty() {
            kv(&mut f, "--filter-from", p.filter_from.trim());
        }
        if p.multi_thread_streams > 0 {
            kv(
                &mut f,
                "--multi-thread-streams",
                &p.multi_thread_streams.to_string(),
            );
        }
        if !p.buffer_size.is_empty() {
            kv(&mut f, "--buffer-size", &p.buffer_size);
        }
        if p.retries > 0 {
            kv(&mut f, "--retries", &p.retries.to_string());
        }
        if p.low_level_retries > 0 {
            kv(
                &mut f,
                "--low-level-retries",
                &p.low_level_retries.to_string(),
            );
        }
        if !p.max_duration.is_empty() {
            kv(&mut f, "--max-duration", &p.max_duration);
        }
        if !p.retries_sleep.is_empty() {
            kv(&mut f, "--retries-sleep", &p.retries_sleep);
        }
        if !p.conn_timeout.is_empty() {
            kv(&mut f, "--contimeout", &p.conn_timeout);
        }
        if !p.io_timeout.is_empty() {
            kv(&mut f, "--timeout", &p.io_timeout);
        }
        if !p.order_by.is_empty() {
            kv(&mut f, "--order-by", &p.order_by);
        }
        if p.check_first {
            f.push("--check-first".to_string());
        }
        if p.immutable {
            f.push("--immutable".to_string());
        }
        if !p.max_transfer.is_empty() {
            kv(&mut f, "--max-transfer", &p.max_transfer);
        }
        if !p.max_delete_size.is_empty() {
            kv(&mut f, "--max-delete-size", &p.max_delete_size);
        }
        if !p.suffix.is_empty() {
            kv(&mut f, "--suffix", &p.suffix);
        }
        if p.suffix_keep_extension {
            f.push("--suffix-keep-extension".to_string());
        }
        if !p.backup_dir.is_empty() {
            kv(&mut f, "--backup-dir", &p.backup_dir);
        }
        if p.size_only {
            f.push("--size-only".to_string());
        }
        if p.update_mode {
            f.push("--update".to_string());
        }
        if p.ignore_existing {
            f.push("--ignore-existing".to_string());
        }
        if p.delete_excluded {
            f.push("--delete-excluded".to_string());
        }
        if p.max_depth > 0 {
            kv(&mut f, "--max-depth", &p.max_depth.to_string());
        }
        match p.delete_timing.trim().to_lowercase().as_str() {
            "before" => f.push("--delete-before".to_string()),
            "after" => f.push("--delete-after".to_string()),
            "during" => f.push("--delete-during".to_string()),
            _ => {}
        }
        if !p.conflict_resolve.is_empty() {
            kv(&mut f, "--conflict-resolve", &p.conflict_resolve);
        }
        if !p.conflict_loser.is_empty() {
            kv(&mut f, "--conflict-loser", &p.conflict_loser);
        }
        if !p.conflict_suffix.is_empty() {
            kv(&mut f, "--conflict-suffix", &p.conflict_suffix);
        }
        if p.resilient {
            f.push("--resilient".to_string());
        }
        if !p.max_lock.is_empty() {
            kv(&mut f, "--max-lock", &p.max_lock);
        }
        if p.check_access {
            f.push("--check-access".to_string());
        }
        f
    }

    /// Run rclone with `args`; parse `--use-json-log` lines (and legacy text
    /// stats) from either stream, emit progress, track per-file status.
    #[allow(clippy::result_large_err)]
    fn execute(
        &self,
        args: &[String],
        on_progress: Option<ProgressFn<'_>>,
        seed_path: &str,
        token: Option<&CancellationToken>,
    ) -> Result<SyncResult, SyncFailedError> {
        let mut result = SyncResult {
            started_at: unix_now(),
            exit_code: -1,
            ..Default::default()
        };
        let state = Mutex::new(SyncState {
            stats: SyncStats {
                stage: "starting".into(),
                ..Default::default()
            },
            tracker: FileTransferTracker::new(),
            stderr_buf: String::new(),
        });
        let emit = || {
            let snap = {
                let mut st = state.lock();
                st.stats.file_transfers = st.tracker.snapshot(st.stats.files_total);
                let mut snap = st.stats.clone();
                snap.last_update = unix_now();
                snap
            };
            if let Some(cb) = on_progress {
                cb(snap);
            }
        };
        // Immediate lifecycle marker for the pre-stats gap.
        emit();

        // Concurrent listing of the files to come. It ends with the run.
        let seed_token = CancellationToken::new();
        let (seed_tx, mut seed_rx) = crossbeam_channel::bounded::<Vec<FileEntry>>(1);

        // (last sign of progress, the counters seen then)
        let progress = Mutex::new((Instant::now(), [0i64; 6]));
        let on_line = |kind: StreamKind, line: &str| {
            {
                let mut guard = state.lock();
                let st = &mut *guard;
                if kind == StreamKind::Stderr {
                    st.stderr_buf.push_str(line);
                    st.stderr_buf.push('\n');
                }
                if !parse_json_stats_line(line, &mut st.stats) {
                    parse_stats_line(line, &mut st.stats);
                }
                update_stage(line, &mut st.stats);
                ingest_json_log_line(line, &mut st.stats, &mut st.tracker);
                let mut seen = progress.lock();
                let (working, listed) = activity(line);
                let s = &st.stats;
                let now = [s.bytes, s.checks, s.files, s.deletes, s.renames, listed];
                if working || now != seen.1 {
                    *seen = (Instant::now(), now);
                }
            }
            emit();
        };

        let (done_tx, done_rx) = crossbeam_channel::bounded::<std::io::Result<i32>>(1);
        let apply_seed = |entries: Vec<FileEntry>| {
            state.lock().tracker.seed_pending(&entries);
            emit();
        };
        // Its own token: the run is stopped by the caller or by the watchdog.
        let kill = CancellationToken::new();
        let mut stalled = false;
        // A healthy run can be silent for long: rclone hashes a whole file
        // before an S3 upload, for one. Each stop doubles the wait, so such a
        // run gets through instead of being stopped every time.
        let slow = match args {
            [_, from, to, ..] => Some(Marker::new(&self.config_path, "slow", from, to)),
            _ => None,
        };
        let stops = slow.as_ref().map_or(0, Marker::count).min(MAX_DOUBLINGS);
        let stall_limit = self.stall_limit * 2u32.pow(stops);
        let tick = crossbeam_channel::tick(Duration::from_millis(100));
        let io_result = std::thread::scope(|sc| {
            let runner = self.runner.as_ref();
            if seed_path.is_empty() {
                drop(seed_tx);
            } else {
                let seed_token = seed_token.clone();
                sc.spawn(move || {
                    if let Ok(entries) = list_tree(
                        runner,
                        &self.config_path,
                        seed_path,
                        MAX_TRACKED_FILES,
                        SEED_LIMIT,
                        &seed_token,
                        &|| false,
                    ) && !entries.is_empty()
                    {
                        let _ = seed_tx.send(entries);
                    }
                });
            }
            sc.spawn(|| {
                let _ = done_tx.send(runner.run_streaming(args, Some(&kill), &on_line));
            });
            loop {
                crossbeam_channel::select! {
                    recv(seed_rx) -> msg => match msg {
                        Ok(entries) => apply_seed(entries),
                        Err(_) => seed_rx = crossbeam_channel::never(),
                    },
                    recv(done_rx) -> r => {
                        seed_token.cancel();
                        break r.unwrap_or_else(|_| Err(std::io::Error::other("rclone runner thread died")));
                    }
                    recv(tick) -> _ => {}
                }
                if !kill.is_cancelled() {
                    if token.is_some_and(|t| t.is_cancelled()) {
                        seed_token.cancel();
                        kill.cancel();
                    } else if progress.lock().0.elapsed() >= stall_limit {
                        stalled = true;
                        kill.cancel();
                    }
                }
            }
        });
        if let Ok(entries) = seed_rx.try_recv() {
            state.lock().tracker.seed_pending(&entries);
        }

        result.ended_at = unix_now();
        {
            let mut st = state.lock();
            result.stderr = st.stderr_buf.clone();
            st.stats.file_transfers = st.tracker.snapshot(st.stats.files_total);
            result.stats = st.stats.clone();
        }
        let code = match io_result {
            Ok(c) => c,
            Err(e) => {
                let message = format!("rclone {}: {}", args.join(" "), e);
                return Err(SyncFailedError {
                    result,
                    message,
                    cancelled: false,
                });
            }
        };
        result.exit_code = code;

        if token.is_some_and(|t| t.is_cancelled()) {
            return Err(SyncFailedError {
                result,
                message: "cancelled".into(),
                cancelled: true,
            });
        }
        if stalled {
            let minutes = stall_limit.as_secs().div_ceil(60);
            let message = format!(
                "No progress for {minutes} min, so the run was stopped. Check the network connection. \
                 If it is fine, run again: the next run waits longer."
            );
            if let Some(slow) = &slow {
                slow.set_count(stops + 1);
            }
            // First, so it is the reason shown for the failure.
            result.stderr = format!(
                "{}\n{}",
                serde_json::json!({"level": "error", "msg": message}),
                result.stderr
            );
            return Err(SyncFailedError {
                result,
                message,
                cancelled: false,
            });
        }
        if code != 0 {
            // Shown, logged and kept in history. A remote can be a connection
            // string with a password, and rclone quotes request URLs.
            let message = crate::rpc::error::sanitize(&format!(
                "rclone {}: exit {} (stderr: {})",
                args.join(" "),
                code,
                truncate_string(&result.stderr, 500)
            ));
            return Err(SyncFailedError {
                result,
                message,
                cancelled: false,
            });
        }
        if stops > 0
            && let Some(slow) = &slow
        {
            slow.clear();
        }
        Ok(result)
    }
}

/// Defaults that keep a run from hanging or locking itself out. A profile's
/// own value replaces the default.
fn safety_flags(action: RcloneAction, p: &ProfileFlags) -> Vec<String> {
    let mut f = Vec::new();
    if p.conn_timeout.is_empty() {
        kv(&mut f, "--contimeout", "30s");
    }
    if p.io_timeout.is_empty() {
        kv(&mut f, "--timeout", "2m");
    }
    if matches!(action, RcloneAction::Bi | RcloneAction::BiResync) {
        // Carry on after an interrupted run instead of demanding a re-sync, and
        // let a lock that is no longer renewed expire.
        if !p.resilient {
            f.push("--resilient".to_string());
        }
        f.push("--recover".to_string());
        if p.max_lock.is_empty() {
            kv(&mut f, "--max-lock", "2m");
        }
    }
    f
}

fn logged_errors(stderr: &str) -> bool {
    stderr.contains(r#""level":"error""#)
}

fn kv(f: &mut Vec<String>, flag: &str, val: &str) {
    f.push(flag.to_string());
    f.push(val.to_string());
}

/// Whether a log line is rclone doing something (not an error or a repeat of
/// the counters), and how many entries it has listed.
fn activity(line: &str) -> (bool, i64) {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return (false, 0);
    };
    let listed = v["stats"]["listed"].as_i64().unwrap_or(0);
    let working =
        v.get("stats").is_none() && matches!(v["level"].as_str(), Some("info" | "notice"));
    (working, listed)
}

impl SyncClient for RcloneClient {
    #[allow(clippy::result_large_err)]
    fn sync(
        &self,
        cfg: &SyncConfig,
        on_progress: Option<ProgressFn<'_>>,
        token: Option<&CancellationToken>,
    ) -> Result<SyncResult, SyncFailedError> {
        RcloneClient::sync(self, cfg, on_progress, token)
    }
}

/// Path to list for the Pending-tab seed: dest for pull, otherwise source.
pub fn pending_seed_path(cfg: &SyncConfig) -> String {
    let (mut src, mut dst) = (cfg.source.clone(), cfg.dest.clone());
    if src.is_empty() || dst.is_empty() {
        if !cfg.source_remote.is_empty() && !cfg.source_path.is_empty() {
            src = format!("{}:{}", cfg.source_remote, cfg.source_path);
        }
        if !cfg.dest_remote.is_empty() && !cfg.dest_path.is_empty() {
            dst = format!("{}:{}", cfg.dest_remote, cfg.dest_path);
        }
    }
    if cfg.action == RcloneAction::Pull {
        dst
    } else {
        src
    }
}

fn resolve_endpoints(cfg: &SyncConfig) -> Result<(String, String), RcloneError> {
    if !cfg.source.is_empty() && !cfg.dest.is_empty() {
        return Ok((cfg.source.clone(), cfg.dest.clone()));
    }
    if cfg.source_remote.is_empty()
        || cfg.source_path.is_empty()
        || cfg.dest_remote.is_empty()
        || cfg.dest_path.is_empty()
    {
        return Err(run_failed("sync", "requires Source+Dest or remotes+paths"));
    }
    Ok((
        format!("{}:{}", cfg.source_remote, cfg.source_path),
        format!("{}:{}", cfg.dest_remote, cfg.dest_path),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rclone::testing::{FakeRunner, Response};
    use std::os::unix::fs::PermissionsExt;

    fn client(fake: &Arc<FakeRunner>) -> RcloneClient {
        RcloneClient::with_runner(fake.clone(), "/cfg/rclone.conf", &Logger::quiet())
    }

    fn cfg(action: RcloneAction) -> SyncConfig {
        SyncConfig {
            action,
            source: "/src".into(),
            dest: "r:dst".into(),
            ..Default::default()
        }
    }

    fn write_exe(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    // ---- build_args ----

    #[test]
    fn build_args_per_action() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        let tail = [
            "--config",
            "/cfg/rclone.conf",
            "--stats",
            "1s",
            "--use-json-log",
            "-v",
        ];
        let cases: [(RcloneAction, Vec<&str>); 8] = [
            (
                RcloneAction::Push,
                vec!["sync", "/src", "r:dst", "--update"],
            ),
            (
                RcloneAction::Pull,
                vec!["sync", "r:dst", "/src", "--update"],
            ),
            (RcloneAction::Bi, vec!["bisync", "/src", "r:dst"]),
            (
                RcloneAction::BiResync,
                vec!["bisync", "/src", "r:dst", "--resync", "--force"],
            ),
            (RcloneAction::Copy, vec!["copy", "/src", "r:dst"]),
            (RcloneAction::Move, vec!["move", "/src", "r:dst"]),
            (RcloneAction::Check, vec!["check", "/src", "r:dst"]),
            (
                RcloneAction::DryRun,
                vec!["sync", "/src", "r:dst", "--dry-run", "--update"],
            ),
        ];
        for (action, head) in cases {
            let mut want: Vec<String> = head
                .iter()
                .chain(tail.iter())
                .map(|s| s.to_string())
                .collect();
            want.extend(["--contimeout", "30s", "--timeout", "2m"].map(String::from));
            if matches!(action, RcloneAction::Bi | RcloneAction::BiResync) {
                want.extend(["--resilient", "--recover", "--max-lock", "2m"].map(String::from));
            }
            assert_eq!(c.build_args(&cfg(action)).unwrap(), want, "{action:?}");
        }
    }

    #[test]
    fn build_args_remote_paths_interval_and_errors() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        let mut cf = SyncConfig {
            action: RcloneAction::Copy,
            source_remote: "a".into(),
            source_path: "x/y".into(),
            dest_remote: "b".into(),
            dest_path: "z".into(),
            stats_interval: "5s".into(),
            ..Default::default()
        };
        let args = c.build_args(&cf).unwrap();
        assert_eq!(&args[..3], ["copy", "a:x/y", "b:z"]);
        assert_eq!(args[6], "5s");
        cf.stats_interval.clear();
        assert_eq!(c.build_args(&cf).unwrap()[6], "1s");
        cf.dest_path.clear();
        let err = c.build_args(&cf).unwrap_err();
        assert_eq!(
            err.to_string(),
            "rclone sync: requires Source+Dest or remotes+paths"
        );
        // Explicit source+dest wins over remotes.
        let both = SyncConfig {
            source: "s".into(),
            dest: "d".into(),
            ..cf
        };
        assert_eq!(&c.build_args(&both).unwrap()[..3], ["copy", "s", "d"]);
    }

    #[test]
    fn build_args_appends_profile_flags_last() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        let mut cf = cfg(RcloneAction::Push);
        cf.profile = Some(ProfileFlags {
            bandwidth: "1M".into(),
            transfers: 3,
            ..Default::default()
        });
        let args = c.build_args(&cf).unwrap();
        let n = args.len();
        assert_eq!(&args[n - 4..], ["--bwlimit", "1M", "--transfers", "3"]);
        assert_eq!(
            &args[n - 8..n - 4],
            ["--contimeout", "30s", "--timeout", "2m"]
        );
    }

    /// A client whose config folder exists, so runs can be recorded.
    fn guarded_client(fake: &Arc<FakeRunner>, dir: &Path) -> RcloneClient {
        let conf = dir.join("rclone.conf");
        RcloneClient::with_runner(fake.clone(), conf.to_str().unwrap(), &Logger::quiet())
    }

    fn listing(size: i64, mod_time: &str) -> Response {
        Response::new().stdout(format!(
            r#"[{{"Path":"big.bin","Size":{size},"ModTime":"{mod_time}"}}]"#
        ))
    }

    fn script_short_target(fake: &FakeRunner) {
        fake.on_contains(
            &["lsjson", "r:dst", "-R"],
            listing(40, &chrono::Utc::now().to_rfc3339()),
        );
        fake.on_contains(
            &["lsjson", "/src", "-R"],
            listing(100, "2020-01-01T00:00:00Z"),
        );
    }

    fn push_profile(p: ProfileFlags) -> SyncConfig {
        SyncConfig {
            profile: Some(p),
            ..cfg(RcloneAction::Push)
        }
    }

    #[test]
    fn a_shorter_edit_on_the_target_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        script_short_target(&fake);
        fake.on(&["cat", "/src/big.bin"], Response::new().stdout("ours"));
        fake.on(&["cat", "r:dst/big.bin"], Response::new().stdout("theirs"));
        fake.on_once(&["sync"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert_eq!(resends(&fake), 0);
    }

    #[test]
    fn a_failed_listing_does_not_forget_the_first_unclean_run() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let marker = Marker::new(&c.config_path, "one-way", "/src", "r:dst");
        let first = Window {
            since: 1000,
            until: None,
        };
        marker.set(first).unwrap();
        // Offline: the listing and the run fail.
        fake.on_contains_once(&["lsjson", "r:dst", "-R"], Response::new().exit(1));
        fake.on_once(&["sync"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        assert_eq!(marker.window().map(|w| w.since), Some(1000));
        // The listing fails once more, but the run itself works.
        fake.on_contains(
            &["lsjson", "r:dst", "-R"],
            listing(40, "1970-01-01T00:20:00Z"),
        );
        fake.on_contains(
            &["lsjson", "/src", "-R"],
            listing(100, "1970-01-01T00:00:01Z"),
        );
        fake.on_contains_once(&["lsjson", "r:dst", "-R"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert_eq!(resends(&fake), 1);
        assert_eq!(marker.window(), None);
    }

    #[test]
    fn one_file_that_cannot_be_sent_again_does_not_block_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        script_short_target(&fake);
        fake.on(&["copy"], Response::new().exit(1));
        fake.on_once(&["sync"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        assert_eq!(fake.calls_for("sync").len(), 2, "the run was skipped");
    }

    #[test]
    fn sending_again_keeps_the_profile_limits_and_backups() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        script_short_target(&fake);
        fake.on(
            &["sync"],
            Response::new().stderr(r#"{"level":"error","msg":"Failed to copy"}"#),
        );
        let p = ProfileFlags {
            bandwidth: "1M".into(),
            backup_dir: "r:old".into(),
            excludes: vec!["*.tmp".into()],
            ..Default::default()
        };
        c.sync(&push_profile(p), None, None).unwrap();
        let call = fake.calls_for("copy").remove(0);
        let has = |a: &str, b: &str| call.windows(2).any(|w| w == [a, b]);
        assert!(has("--bwlimit", "1M") && has("--backup-dir", "r:old"));
        assert!(!call.contains(&"--exclude".to_string()));
        // Never against `--immutable`.
        let p = ProfileFlags {
            immutable: true,
            ..Default::default()
        };
        c.sync(&push_profile(p), None, None).unwrap();
        assert_eq!(resends(&fake), 1);
    }

    #[test]
    fn two_operations_never_share_the_list_of_files_to_send() {
        let list = |to: &str| Marker::new("/cfg/rclone.conf", "one-way", "/src", to).list_path();
        assert_ne!(list("r:a"), list("r:b"));
    }

    #[test]
    fn a_local_target_is_never_repaired() {
        let src = "/local";
        let pull = cfg(RcloneAction::Pull);
        assert_eq!(recovery::guarded_direction(&pull, src, "r:x"), None);
        let push = cfg(RcloneAction::Push);
        assert!(recovery::guarded_direction(&push, src, "r:x").is_some());
    }

    #[test]
    fn stop_works_while_the_two_sides_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        fake.on_once(&["sync"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        fake.on(&["lsjson"], Response::new().hang_until_cancelled());
        let token = CancellationToken::new();
        let t = token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            t.cancel();
        });
        let e = c
            .sync(&cfg(RcloneAction::Push), None, Some(&token))
            .unwrap_err();
        assert!(e.cancelled);
        assert_eq!(fake.calls_for("sync").len(), 1);
    }

    /// Path 1 on a remote, as after a two-way run that did not finish.
    fn unclean_resync(c: &RcloneClient) -> (SyncConfig, Marker) {
        let cfg = SyncConfig {
            action: RcloneAction::BiResync,
            source: "r:one".into(),
            dest: "/two".into(),
            ..Default::default()
        };
        let marker = Marker::new(&c.config_path, "bisync", "r:one", "/two");
        marker
            .set(Window {
                since: recovery::unix_now(),
                until: None,
            })
            .unwrap();
        (cfg, marker)
    }

    fn script_short_path1(fake: &FakeRunner) {
        fake.on_contains(
            &["lsjson", "r:one", "-R"],
            listing(40, &chrono::Utc::now().to_rfc3339()),
        );
        fake.on_contains(
            &["lsjson", "/two", "-R"],
            listing(100, "2020-01-01T00:00:00Z"),
        );
    }

    #[test]
    fn a_resync_repairs_cut_files_on_path1_first() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, marker) = unclean_resync(&c);
        script_short_path1(&fake);
        c.sync(&cfg, None, None).unwrap();
        let calls = fake.calls();
        let at = |f: &dyn Fn(&Vec<String>) -> bool| calls.iter().position(f);
        let repair = at(&|a| a[..3] == ["copy", "/two", "r:one"]).expect("repair");
        assert!(repair < at(&|a| a[0] == "bisync").expect("re-sync"));
        assert_eq!(marker.window(), None);
    }

    #[test]
    fn a_resync_that_cannot_repair_is_refused() {
        let failing: [&[&str]; 3] = [&["lsjson", "r:one", "-R"], &["cat"], &["copy"]];
        for fail in failing {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(FakeRunner::new());
            let c = guarded_client(&fake, dir.path());
            let (cfg, marker) = unclean_resync(&c);
            script_short_path1(&fake);
            // The latest script wins.
            fake.on_contains(fail, Response::new().stderr("offline").exit(1));
            let e = c.sync(&cfg, None, None).expect_err(fail[0]);
            assert!(
                e.message.starts_with("Re-sync was not run"),
                "{fail:?}: {}",
                e.message
            );
            assert!(!e.cancelled);
            assert!(fake.calls_for("bisync").is_empty(), "{fail:?}");
            assert!(marker.window().is_some(), "{fail:?}");
        }
    }

    #[test]
    fn a_resync_is_not_held_up_without_reason() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, marker) = unclean_resync(&c);
        // A folder that was never created has nothing cut in it.
        fake.on(
            &["lsjson"],
            Response::new()
                .stderr("error listing: directory not found")
                .exit(3),
        );
        c.sync(&cfg, None, None).unwrap();
        // With no unfinished run there is nothing to look at.
        assert_eq!(marker.window(), None);
        // Only the repair lists path 2.
        let listed = || {
            let calls = fake.calls_for("lsjson");
            calls.iter().filter(|a| a[1] == "/two").count()
        };
        let before = listed();
        c.sync(&cfg, None, None).unwrap();
        assert_eq!(listed(), before);
        assert_eq!(fake.calls_for("bisync").len(), 2);
    }

    /// Runs a re-sync and says whether path 1 was repaired before it.
    fn repaired(fake: &FakeRunner, c: &RcloneClient, cfg: &SyncConfig) -> bool {
        c.sync(cfg, None, None).unwrap();
        assert_eq!(fake.calls_for("bisync").len(), 1);
        !fake.calls_for("copy").is_empty() || !fake.calls_for("copyto").is_empty()
    }

    #[test]
    fn a_resync_repairs_a_cut_file_with_the_time_of_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, _) = unclean_resync(&c);
        script_short_path1(&fake);
        fake.on_contains(
            &["lsjson", "r:one", "-R"],
            listing(40, "2020-01-01T00:00:00Z"),
        );
        assert!(repaired(&fake, &c, &cfg));
    }

    #[test]
    fn a_resync_repairs_after_any_run_that_wrote_to_path1() {
        // The two sides were swapped, or a push was turned into a two-way sync.
        for kind in ["bisync", "one-way"] {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(FakeRunner::new());
            let c = guarded_client(&fake, dir.path());
            let (cfg, own) = unclean_resync(&c);
            own.clear();
            script_short_path1(&fake);
            let window = Window {
                since: 1000,
                until: Some(2000),
            };
            Marker::new(&c.config_path, kind, "/two", "r:one")
                .set(window)
                .unwrap();
            assert!(repaired(&fake, &c, &cfg), "{kind}");
        }
    }

    #[test]
    fn a_resync_repairs_after_a_record_that_a_crash_left_empty() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, marker) = unclean_resync(&c);
        std::fs::write(marker.list_path().with_extension(""), "").unwrap();
        assert!(marker.is_set() && marker.window().is_none());
        script_short_path1(&fake);
        assert!(repaired(&fake, &c, &cfg));
    }

    #[test]
    fn a_resync_repair_ignores_rules_that_hide_one_side() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (mut cfg, _) = unclean_resync(&c);
        cfg.profile = Some(ProfileFlags {
            max_age: "1h".into(),
            max_size: "50".into(),
            exclude_if_present: ".nosync".into(),
            excludes: vec!["*.tmp".into()],
            ..Default::default()
        });
        script_short_path1(&fake);
        assert!(repaired(&fake, &c, &cfg));
        let calls = fake.calls_for("lsjson");
        let lists: Vec<_> = calls.iter().filter(|a| a.contains(&"-R".into())).collect();
        assert!(lists.iter().any(|a| a.contains(&"--exclude".into())));
        for flag in ["--max-age", "--max-size", "--exclude-if-present"] {
            assert!(!lists.iter().any(|a| a[1] == "/two"
                && a.contains(&"--exclude".into())
                && a.contains(&flag.into())));
        }
    }

    #[test]
    fn a_resync_leaves_a_large_edited_file_alone() {
        const MIB: i64 = 1 << 20;
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, _) = unclean_resync(&c);
        let now = chrono::Utc::now().to_rfc3339();
        fake.on_contains(&["lsjson", "r:one", "-R"], listing(3 * MIB, &now));
        let old = "2020-01-01T00:00:00Z";
        fake.on_contains(&["lsjson", "/two", "-R"], listing(4 * MIB, old));
        // The last part is the same (say, all zeros); the start was edited.
        fake.on_contains(
            &["cat", "r:one/big.bin", "0"],
            Response::new().stdout("new"),
        );
        fake.on_contains(&["cat", "/two/big.bin", "0"], Response::new().stdout("old"));
        assert!(!repaired(&fake, &c, &cfg));
    }

    #[test]
    fn a_resync_sends_a_file_under_the_name_it_has_on_path1() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, _) = unclean_resync(&c);
        let list = |name: &str, size: i64| {
            Response::new().stdout(format!(
                r#"[{{"Path":"{name}","Name":"{name}","Size":{size}}}]"#
            ))
        };
        fake.on_contains(&["lsjson", "r:one", "-R"], list("\u{e9}", 40));
        fake.on_contains(&["lsjson", "/two", "-R"], list("e\u{301}", 100));
        assert!(repaired(&fake, &c, &cfg));
        let sent = fake.calls_for("copyto");
        assert_eq!(sent[0][1..3], ["/two/e\u{301}", "r:one/\u{e9}"]);
    }

    #[test]
    fn a_resync_is_refused_when_path1_changed_during_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, _) = unclean_resync(&c);
        script_short_path1(&fake);
        fake.on_contains_once(
            &["lsjson", "r:one", "-R"],
            listing(41, "2026-01-01T00:00:00Z"),
        );
        c.sync(&cfg, None, None).unwrap_err();
        assert!(fake.calls_for("copy").is_empty() && fake.calls_for("bisync").is_empty());
    }

    #[test]
    fn a_resync_is_refused_when_only_a_folder_inside_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let (cfg, _) = unclean_resync(&c);
        script_short_path1(&fake);
        let gone = Response::new().stderr("x: error listing: directory not found");
        fake.on_contains(&["lsjson", "/two", "-R"], gone.exit(3));
        c.sync(&cfg, None, None).unwrap_err();
        assert!(fake.calls_for("bisync").is_empty());
    }

    #[test]
    fn a_missing_source_folder_does_not_forget_the_first_unclean_run() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let marker = Marker::new(&c.config_path, "one-way", "/src", "r:dst");
        marker
            .set(Window {
                since: 1000,
                until: None,
            })
            .unwrap();
        // The drive with the source is not plugged in.
        let gone = Response::new().stderr("error listing: directory not found");
        fake.on(&["lsjson", "/src"], gone.exit(3));
        fake.on(&["sync"], Response::new().exit(3));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        assert_eq!(marker.window().map(|w| w.since), Some(1000));
    }

    #[test]
    fn contents_are_compared_byte_by_byte() {
        let dir = tempfile::tempdir().unwrap();
        let cat = ProcessRunner::new("/bin/cat");
        let digest = |bytes: &[u8]| {
            let file = dir.path().join("f");
            std::fs::write(&file, bytes).unwrap();
            let args = sv(&[&file.to_string_lossy()]);
            cat.digest_stdout(&args, None, &|_| {}).unwrap().1
        };
        // Neither is valid UTF-8, so as text both read the same.
        assert_ne!(digest(b"caf\xe8"), digest(b"caf\xe9"));
        assert_ne!(digest(b"a"), digest(b"a\n"));
        assert_eq!(digest(b"caf\xe8"), digest(b"caf\xe8"));
    }

    /// A record that a run writing `from` into `to` did not finish.
    fn unclean(c: &RcloneClient, from: &str, to: &str) -> Marker {
        let marker = Marker::new(&c.config_path, "one-way", from, to);
        let window = Window {
            since: recovery::unix_now(),
            until: None,
        };
        marker.set(window).unwrap();
        marker
    }

    fn filters(call: &[String]) -> Vec<&str> {
        let pairs = call.windows(2).filter(|w| w[0] == "--filter");
        pairs.map(|w| w[1].as_str()).collect()
    }

    /// formal/PairRuns.tla: a record stays while a run it stands for is going.
    #[test]
    #[allow(clippy::result_large_err)]
    fn a_second_run_does_not_remove_the_record_of_one_still_going() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = Arc::new(guarded_client(&fake, dir.path()));
        fake.on_once(&["sync"], Response::new().hang_until_cancelled());
        let first = CancellationToken::new();
        let run = |token: CancellationToken| {
            let c = c.clone();
            std::thread::spawn(move || {
                c.sync(&push_profile(Default::default()), None, Some(&token))
            })
        };
        let a = run(first.clone());
        while fake.calls_for("sync").is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = run(CancellationToken::new());
        let marker = Marker::new(&c.config_path, "one-way", "/src", "r:dst");
        let start = Instant::now();
        while !b.is_finished() && start.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let kept = marker.is_set();
        first.cancel();
        assert!(a.join().unwrap().is_err());
        assert!(b.join().unwrap().is_ok());
        assert!(kept, "the record of the run still going was removed");
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn stop_works_while_waiting_for_another_run_of_the_same_folders() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = Arc::new(guarded_client(&fake, dir.path()));
        fake.on_once(&["sync"], Response::new().hang_until_cancelled());
        let first = CancellationToken::new();
        let a = {
            let (c, token) = (c.clone(), first.clone());
            std::thread::spawn(move || {
                c.sync(&push_profile(Default::default()), None, Some(&token))
            })
        };
        while fake.calls_for("sync").is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The other direction between the same two is the same pair.
        let second = CancellationToken::new();
        second.cancel();
        let err = c
            .sync(&cfg(RcloneAction::Pull), None, Some(&second))
            .unwrap_err();
        assert!(err.cancelled);
        assert_eq!(fake.calls_for("sync").len(), 1, "the second run started");
        first.cancel();
        let _ = a.join().unwrap();
    }

    #[test]
    fn an_unreadable_folder_names_the_cause() {
        let line = r#"2026/12/26 06:33:21 CRITICAL: Failed to create file system for "cloud:docs": read metadata failed: Propfind "http://127.0.0.1:1/docs": dial tcp 127.0.0.1:1: connect: connection refused"#;
        assert_eq!(
            why(line),
            "dial tcp 127.0.0.1:1: connect: connection refused"
        );
        assert_eq!(
            why("x\n2026/12/26 06:33:21 CRITICAL: no space\n"),
            "no space"
        );
        assert_eq!(why(""), "");
    }

    /// One run writes `/x/b`; another that uses it, a folder in it or one
    /// around it waits, and one that shares nothing does not.
    #[test]
    #[allow(clippy::result_large_err)]
    fn a_run_waits_for_every_run_that_writes_a_folder_it_uses() {
        let push = |from: &str, to: &str| SyncConfig {
            action: RcloneAction::Push,
            source: from.into(),
            dest: to.into(),
            ..Default::default()
        };
        let preview = |from: &str, to: &str| SyncConfig {
            profile: Some(ProfileFlags {
                dry_run: true,
                ..Default::default()
            }),
            ..push(from, to)
        };
        for (second, waits) in [
            (push("/x/b", "/x/c"), true),
            (push("/x/b/in", "/x/c"), true),
            (push("/y", "/x"), true),
            (push("/x/c", "/x/a/in"), true),
            (preview("/x/b", "/x/c"), true),
            (push("/x/a", "/x/c"), false),
            (push("/x/bb", "/x/c"), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(FakeRunner::new());
            let c = Arc::new(guarded_client(&fake, dir.path()));
            fake.on_once(&["sync"], Response::new().hang_until_cancelled());
            let first = CancellationToken::new();
            let a = {
                let (c, token) = (c.clone(), first.clone());
                std::thread::spawn(move || c.sync(&push("/x/a", "/x/b"), None, Some(&token)))
            };
            while fake.calls_for("sync").is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let said = Arc::new(AtomicBool::new(false));
            let b = {
                let (c, said, cfg) = (c.clone(), said.clone(), second.clone());
                std::thread::spawn(move || {
                    let tell = |s: SyncStats| {
                        if s.stage == "waiting" {
                            said.store(true, Ordering::SeqCst);
                        }
                    };
                    c.sync(&cfg, Some(&tell), None)
                })
            };
            let start = Instant::now();
            while !b.is_finished() && start.elapsed() < Duration::from_millis(400) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let what = format!("{} -> {}", second.source, second.dest);
            assert_eq!(b.is_finished(), !waits, "{what}");
            assert_eq!(said.load(Ordering::SeqCst), waits, "{what}");
            first.cancel();
            assert!(a.join().unwrap().is_err());
            b.join().unwrap().unwrap();
        }
    }

    #[test]
    fn a_push_repairs_after_a_record_that_a_crash_left_empty() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let marker = unclean(&c, "/src", "r:dst");
        std::fs::write(marker.list_path().with_extension(""), "").unwrap();
        script_short_target(&fake);
        c.sync(&push_profile(Default::default()), None, None)
            .unwrap();
        assert!(resends(&fake) > 0, "the cut file was not sent again");
    }

    #[test]
    fn a_pull_keeps_the_file_an_interrupted_push_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let push = unclean(&c, "/src", "r:dst");
        script_short_target(&fake);
        let p = ProfileFlags {
            includes: vec!["*.bin".into()],
            excludes: vec!["*.tmp".into()],
            delete_excluded: true,
            ..Default::default()
        };
        let pull = SyncConfig {
            profile: Some(p),
            ..cfg(RcloneAction::Pull)
        };
        let result = c.sync(&pull, None, None).unwrap();
        assert!(
            result
                .notice
                .ends_with("Run the push again to finish them. Kept: big.bin"),
            "{}",
            result.notice
        );
        let call = fake.calls_for("copy").remove(0);
        // Ours first: an include would otherwise win over it.
        assert_eq!(filters(&call), ["- /big.bin", "+ *.bin", "- *.tmp", "- **"]);
        for gone in ["--include", "--exclude", "--delete-excluded"] {
            assert!(!call.iter().any(|a| a == gone), "{gone}");
        }
        // The push still has to finish the file.
        assert!(push.window().is_some());
    }

    #[test]
    fn a_push_keeps_the_file_an_interrupted_pull_cut_short() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        unclean(&c, "r:dst", "/src");
        fake.on_contains(
            &["lsjson", "/src", "-R"],
            listing(40, &chrono::Utc::now().to_rfc3339()),
        );
        fake.on_contains(
            &["lsjson", "r:dst", "-R"],
            listing(100, "2020-01-01T00:00:00Z"),
        );
        let result = c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert!(
            result.notice.contains("Run that sync again"),
            "{}",
            result.notice
        );
        assert_eq!(filters(&fake.calls_for("copy")[0]), ["- /big.bin"]);
    }

    #[test]
    fn a_two_way_run_that_did_not_finish_also_holds_cut_files() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let marker = Marker::new(&c.config_path, "bisync", "/src", "r:dst");
        marker.set_count(1);
        script_short_target(&fake);
        let result = c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        assert!(
            result.notice.contains("two-way sync again"),
            "{}",
            result.notice
        );
    }

    #[test]
    fn a_real_edit_on_the_other_side_still_comes_down() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        unclean(&c, "/src", "r:dst");
        script_short_target(&fake);
        fake.on(&["cat", "/src/big.bin"], Response::new().stdout("ours"));
        fake.on(&["cat", "r:dst/big.bin"], Response::new().stdout("theirs"));
        let result = c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        assert_eq!(result.notice, "");
        assert!(filters(&fake.calls_for("sync")[0]).is_empty());
    }

    /// A file saved during an unfinished push: the remote copy is newer and
    /// is not the start of what was saved.
    fn edited_while_sent(fake: &FakeRunner, saved: i64, remote: i64) {
        let at = |secs: i64| {
            (chrono::Utc::now() + chrono::Duration::seconds(secs))
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string()
        };
        fake.on_contains(&["lsjson", "/src", "-R"], listing(saved, &at(1)));
        fake.on_contains(&["lsjson", "r:dst", "-R"], listing(remote, &at(2)));
        fake.on(&["cat", "/src/big.bin"], Response::new().stdout("edit"));
        fake.on(&["cat", "r:dst/big.bin"], Response::new().stdout("cut"));
    }

    /// The other copy goes to the edit's side first, then the edit goes over.
    fn assert_kept_both(fake: &FakeRunner, result: &SyncResult) {
        let sent: Vec<(String, String)> = fake
            .calls_for("copyto")
            .iter()
            .map(|a| (a[1].clone(), a[2].clone()))
            .collect();
        let copy = sent[0].1.strip_prefix("/src/").unwrap().to_string();
        assert!(copy.starts_with("big.bin.conflict-"), "{copy}");
        assert_eq!(
            sent[0],
            ("r:dst/big.bin".to_string(), format!("/src/{copy}"))
        );
        assert_eq!(sent.len(), 1);
        // Then the other copy and the edit, each by name, edit's side to the other.
        let calls = fake.calls_for("copy");
        let listed = calls.iter().filter(|a| {
            a[1] == "/src" && a[2] == "r:dst" && a.contains(&"--files-from-raw".into())
        });
        assert_eq!(listed.count(), 2, "{calls:?}");
        assert!(
            result.notice.contains("both versions were kept") && result.notice.ends_with(&copy),
            "{}",
            result.notice
        );
    }

    #[test]
    fn an_edit_saved_during_a_broken_push_is_kept_with_the_other_copy() {
        // Longer, shorter and equal: none is the start of the saved file.
        for remote in [150, 40, 100] {
            for action in [RcloneAction::Push, RcloneAction::Pull] {
                let dir = tempfile::tempdir().unwrap();
                let fake = Arc::new(FakeRunner::new());
                let c = guarded_client(&fake, dir.path());
                unclean(&c, "/src", "r:dst");
                edited_while_sent(&fake, 100, remote);
                let result = c.sync(&cfg(action), None, None).unwrap();
                assert_kept_both(&fake, &result);
            }
        }
    }

    #[test]
    fn a_second_copy_does_not_replace_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        for _ in 0..2 {
            unclean(&c, "/src", "r:dst");
            edited_while_sent(&fake, 100, 150);
            c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        let sent = fake.calls_for("copyto");
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0][2], sent[1][2]);
    }

    #[test]
    fn a_resync_keeps_both_versions_of_an_edit_saved_during_a_broken_run() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        unclean(&c, "/src", "r:dst");
        edited_while_sent(&fake, 100, 40);
        // Path 1 is the cut side of the re-sync.
        let resync = SyncConfig {
            source: "r:dst".into(),
            dest: "/src".into(),
            ..cfg(RcloneAction::BiResync)
        };
        let result = c.sync(&resync, None, None).unwrap();
        assert_kept_both(&fake, &result);
    }

    #[test]
    fn an_edit_that_cannot_be_kept_stops_the_pull() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        unclean(&c, "/src", "r:dst");
        edited_while_sent(&fake, 100, 150);
        fake.on(&["copyto"], Response::new().exit(1));
        let error = c.sync(&cfg(RcloneAction::Pull), None, None).unwrap_err();
        assert_eq!(error.message, HOLD_REFUSED);
        assert!(fake.calls_for("sync").is_empty());
    }

    #[test]
    fn the_start_of_the_saved_file_and_a_clean_history_make_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        edited_while_sent(&fake, 100, 40);
        // Nothing on record: an ordinary pull.
        c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        assert!(fake.calls_for("copyto").is_empty());
        unclean(&c, "/src", "r:dst");
        fake.on(&["cat", "/src/big.bin"], Response::new().stdout("cut"));
        let result = c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        assert!(fake.calls_for("copyto").is_empty());
        assert!(!result.notice.contains("both versions"));
    }

    #[test]
    fn a_pull_that_cannot_compare_changes_nothing() {
        let failing: [&[&str]; 2] = [&["lsjson", "r:dst", "-R"], &["cat"]];
        for fail in failing {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(FakeRunner::new());
            let c = guarded_client(&fake, dir.path());
            unclean(&c, "/src", "r:dst");
            script_short_target(&fake);
            fake.on_contains(fail, Response::new().stderr("offline").exit(1));
            let e = c
                .sync(&cfg(RcloneAction::Pull), None, None)
                .expect_err(fail[0]);
            assert!(
                e.message.starts_with("Nothing was changed"),
                "{}",
                e.message
            );
            assert!(fake.calls_for("sync").is_empty(), "{fail:?}");
        }
    }

    #[test]
    fn a_pull_does_not_delete_what_an_interrupted_push_never_sent() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        unclean(&c, "/src", "r:dst");
        fake.on_contains(
            &["lsjson", "/src", "-R"],
            listing(100, "2020-01-01T00:00:00Z"),
        );
        fake.on_contains(&["lsjson", "r:dst", "-R"], Response::new().stdout("[]"));
        let p = ProfileFlags {
            delete_timing: "during".into(),
            excludes: vec!["*.tmp".into()],
            ..Default::default()
        };
        let pull = SyncConfig {
            profile: Some(p),
            ..cfg(RcloneAction::Pull)
        };
        let result = c.sync(&pull, None, None).unwrap();
        assert!(
            result.notice.ends_with("Kept: big.bin"),
            "{}",
            result.notice
        );
        assert!(fake.calls_for("sync").is_empty());
        let call = fake.calls_for("copy").remove(0);
        assert_eq!(call[1..3], ["r:dst", "/src"]);
        assert!(!call.iter().any(|a| a.starts_with("--delete")));
        assert!(call.iter().any(|a| a == "--exclude"));
    }

    #[test]
    fn without_an_unfinished_run_a_pull_is_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        script_short_target(&fake);
        let result = c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        assert_eq!(result.notice, "");
        assert!(fake.calls_for("cat").is_empty());
        let args = c.build_args(&cfg(RcloneAction::Pull)).unwrap();
        assert_eq!(fake.calls_for("sync")[0], args);
    }

    #[test]
    fn a_pull_that_did_not_finish_is_on_record_until_one_does() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let marker = Marker::new(&c.config_path, "one-way", "r:dst", "/src");
        fake.on_once(&["sync"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Pull), None, None).unwrap_err();
        assert!(marker.window().is_some());
        // Until then a push deletes nothing. Running the pull again, as it
        // advises, ends that.
        c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        assert_eq!(marker.window(), None);
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert_eq!(fake.calls_for("sync").len(), 3);
    }

    #[test]
    fn a_push_that_may_not_replace_files_keeps_its_record_while_one_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let marker = unclean(&c, "/src", "r:dst");
        script_short_target(&fake);
        let push = push_profile(ProfileFlags {
            immutable: true,
            ..Default::default()
        });
        c.sync(&push, None, None).unwrap();
        assert!(marker.window().is_some());
        fake.on_contains(
            &["lsjson", "r:dst", "-R"],
            listing(100, "2020-01-01T00:00:00Z"),
        );
        c.sync(&push, None, None).unwrap();
        assert_eq!(marker.window(), None);
    }

    #[test]
    fn a_pull_holds_a_cut_file_whose_local_copy_changed_case() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        unclean(&c, "/src", "r:dst");
        script_short_target(&fake);
        fake.on_contains(
            &["lsjson", "/src", "-R"],
            Response::new().stdout(r#"[{"Path":"BIG.bin","Name":"BIG.bin","Size":100}]"#),
        );
        c.sync(&cfg(RcloneAction::Pull), None, None).unwrap();
        let call = fake.calls_for("copy").remove(0);
        assert_eq!(filters(&call), ["- /big.bin", "- /BIG.bin"]);
    }

    #[test]
    fn a_two_way_run_after_an_unfinished_push_keeps_the_losing_copy() {
        for (from, to) in [("/src", "r:dst"), ("r:dst", "/src")] {
            let dir = tempfile::tempdir().unwrap();
            let fake = Arc::new(FakeRunner::new());
            let c = guarded_client(&fake, dir.path());
            unclean(&c, from, to);
            let bi = SyncConfig {
                profile: Some(ProfileFlags {
                    conflict_loser: "delete".into(),
                    ..Default::default()
                }),
                ..cfg(RcloneAction::Bi)
            };
            c.sync(&bi, None, None).unwrap();
            let call = fake.calls_for("bisync").remove(0);
            assert!(
                call.windows(2).any(|w| w == ["--conflict-loser", "num"]),
                "{from}"
            );
        }
    }

    #[test]
    fn after_an_unclean_two_way_run_the_losing_copy_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        let p = ProfileFlags {
            conflict_resolve: "path2".into(),
            conflict_loser: "delete".into(),
            ..Default::default()
        };
        let cf = SyncConfig {
            profile: Some(p),
            ..cfg(RcloneAction::Bi)
        };
        fake.on_once(&["bisync"], Response::new().exit(1));
        c.sync(&cf, None, None).unwrap_err();
        c.sync(&cf, None, None).unwrap();
        c.sync(&cf, None, None).unwrap();
        let losers: Vec<String> = fake
            .calls_for("bisync")
            .iter()
            .map(|c| c[c.iter().position(|a| a == "--conflict-loser").unwrap() + 1].clone())
            .collect();
        assert_eq!(losers, ["delete", "num", "delete"]);
    }

    #[test]
    fn a_silent_but_healthy_run_is_not_stopped_every_time() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let mut c = guarded_client(&fake, dir.path());
        let limit = Duration::from_millis(100);
        c.set_stall_limit(limit);
        fake.on(&["copy"], Response::new().hang_until_cancelled());
        let stopped_after = || {
            let start = Instant::now();
            let e = c.sync(&cfg(RcloneAction::Copy), None, None).unwrap_err();
            assert!(e.message.starts_with("No progress for"), "{}", e.message);
            start.elapsed()
        };
        let waits = || {
            let args = fake.calls_for("copy").pop().unwrap();
            Marker::new(&c.config_path, "slow", &args[1], &args[2]).count()
        };
        // Each stop doubles the wait. Only the lower bound is timed: a busy
        // machine can make a stop late, never early.
        for stops in 0..3 {
            assert!(stopped_after() >= limit * 2u32.pow(stops));
            assert_eq!(waits(), stops + 1);
        }
        // A run that worked resets the wait.
        fake.on(&["copy"], Response::new());
        c.sync(&cfg(RcloneAction::Copy), None, None).unwrap();
        assert_eq!(waits(), 0);
    }

    fn resends(fake: &FakeRunner) -> usize {
        fake.calls_for("copy")
            .iter()
            .filter(|c| c.iter().any(|a| a == "--ignore-times"))
            .count()
    }

    #[test]
    fn a_failed_run_is_repaired_by_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        script_short_target(&fake);
        fake.on_once(&["sync"], Response::new().exit(1));
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        assert_eq!(resends(&fake), 0);
        // A new client is a new process: the record is on disk.
        let c = guarded_client(&fake, dir.path());
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert_eq!(resends(&fake), 1);
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert_eq!(resends(&fake), 1, "a clean run leaves nothing to check");
    }

    #[test]
    fn a_retry_that_reports_success_is_still_checked() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeRunner::new());
        let c = guarded_client(&fake, dir.path());
        script_short_target(&fake);
        fake.on(
            &["sync"],
            Response::new().stderr(r#"{"level":"error","msg":"Failed to copy"}"#),
        );
        c.sync(&cfg(RcloneAction::Push), None, None).unwrap();
        assert_eq!(resends(&fake), 1);
    }

    #[test]
    fn a_dead_bisync_lock_is_removed_and_the_run_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("x..y.lck");
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        std::fs::write(&lock, format!(r#"{{"PID":"{}"}}"#, child.id())).unwrap();
        child.wait().unwrap();
        let fake = Arc::new(FakeRunner::new());
        fake.on_once(
            &["bisync"],
            Response::new()
                .stderr(format!("prior lock file found: {}", lock.display()))
                .exit(7),
        );
        client(&fake)
            .sync(&cfg(RcloneAction::Bi), None, None)
            .unwrap();
        assert_eq!(fake.calls_for("bisync").len(), 2);
        assert!(!lock.exists());
    }

    #[test]
    fn a_run_with_no_progress_is_stopped() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["copy"], Response::new().hang_until_cancelled());
        let mut c = client(&fake);
        c.set_stall_limit(Duration::from_millis(200));
        let e = c.sync(&cfg(RcloneAction::Copy), None, None).unwrap_err();
        assert!(!e.cancelled);
        assert!(e.message.starts_with("No progress for"), "{}", e.message);
    }

    #[test]
    fn profile_to_flags_empty_and_order() {
        assert!(RcloneClient::profile_to_flags(&ProfileFlags::default()).is_empty());
        let p = ProfileFlags {
            use_list_r: true,
            bandwidth: "10M".into(),
            transfers: 4,
            checkers: 8,
            tps_limit: 4.0,
            min_age: "1d".into(),
            max_age: "2d".into(),
            min_size: "1k".into(),
            max_size: "1G".into(),
            exclude_if_present: ".nosync".into(),
            max_delete: 5,
            filter_from: "rules.txt".into(),
            dry_run: true,
            no_unicode_normalize: true,
            includes: vec![" *.txt ".into(), "  ".into()],
            excludes: vec!["tmp/**".into()],
            multi_thread_streams: 2,
            buffer_size: "16M".into(),
            retries: 3,
            low_level_retries: 10,
            max_duration: "1h".into(),
            retries_sleep: "2s".into(),
            conn_timeout: "30s".into(),
            io_timeout: "5m".into(),
            order_by: "size".into(),
            check_first: true,
            immutable: true,
            max_transfer: "5G".into(),
            max_delete_size: "1G".into(),
            suffix: ".bak".into(),
            suffix_keep_extension: true,
            backup_dir: "bk".into(),
            size_only: true,
            update_mode: true,
            ignore_existing: true,
            delete_excluded: true,
            max_depth: 3,
            delete_timing: " After ".into(),
            conflict_resolve: "newer".into(),
            conflict_loser: "delete".into(),
            conflict_suffix: "conflict".into(),
            resilient: true,
            max_lock: "2m".into(),
            check_access: true,
        };
        let want = [
            "--bwlimit",
            "10M",
            "--transfers",
            "4",
            "--checkers",
            "8",
            "--tpslimit",
            "4.0",
            "--min-age",
            "1d",
            "--max-age",
            "2d",
            "--min-size",
            "1k",
            "--max-size",
            "1G",
            "--exclude-if-present",
            ".nosync",
            "--max-delete",
            "5",
            "--dry-run",
            "--no-unicode-normalization",
            "--include",
            "*.txt",
            "--exclude",
            "tmp/**",
            "--filter-from",
            "rules.txt",
            "--multi-thread-streams",
            "2",
            "--buffer-size",
            "16M",
            "--retries",
            "3",
            "--low-level-retries",
            "10",
            "--max-duration",
            "1h",
            "--retries-sleep",
            "2s",
            "--contimeout",
            "30s",
            "--timeout",
            "5m",
            "--order-by",
            "size",
            "--check-first",
            "--immutable",
            "--max-transfer",
            "5G",
            "--max-delete-size",
            "1G",
            "--suffix",
            ".bak",
            "--suffix-keep-extension",
            "--backup-dir",
            "bk",
            "--size-only",
            "--update",
            "--ignore-existing",
            "--delete-excluded",
            "--max-depth",
            "3",
            "--delete-after",
            "--conflict-resolve",
            "newer",
            "--conflict-loser",
            "delete",
            "--conflict-suffix",
            "conflict",
            "--resilient",
            "--max-lock",
            "2m",
            "--check-access",
        ];
        assert_eq!(RcloneClient::profile_to_flags(&p), want);
        for (t, flag) in [("before", "--delete-before"), ("DURING", "--delete-during")] {
            let p = ProfileFlags {
                delete_timing: t.into(),
                ..Default::default()
            };
            assert_eq!(RcloneClient::profile_to_flags(&p), [flag]);
        }
        let p = ProfileFlags {
            delete_timing: "bogus".into(),
            tps_limit: 0.5,
            ..Default::default()
        };
        assert_eq!(RcloneClient::profile_to_flags(&p), ["--tpslimit", "0.5"]);
    }

    #[test]
    fn pending_seed_path_by_action() {
        assert_eq!(pending_seed_path(&cfg(RcloneAction::Push)), "/src");
        assert_eq!(pending_seed_path(&cfg(RcloneAction::Pull)), "r:dst");
        let c = SyncConfig {
            source_remote: "a".into(),
            source_path: "p".into(),
            dest_remote: "b".into(),
            dest_path: "q".into(),
            ..Default::default()
        };
        assert_eq!(pending_seed_path(&c), "a:p");
        let c = SyncConfig {
            action: RcloneAction::Pull,
            ..c
        };
        assert_eq!(pending_seed_path(&c), "b:q");
    }

    // ---- binary resolution ----

    #[test]
    fn resolve_binary_explicit_and_path_lookup() {
        let d = tempfile::tempdir().unwrap();
        let bin = write_exe(d.path(), "my-rclone");
        let dir = d.path().to_str().unwrap();
        // Name found via the explicit PATH string.
        assert_eq!(
            resolve_binary_with(Some("my-rclone"), dir, None).unwrap(),
            format!("{dir}/my-rclone")
        );
        // Absolute path: not a PATH hit, but an executable file.
        assert_eq!(
            resolve_binary_with(Some(bin.to_str().unwrap()), "", None).unwrap(),
            bin.to_str().unwrap()
        );
        // Missing / not executable.
        let nonexec = d.path().join("plain");
        std::fs::write(&nonexec, "x").unwrap();
        for bad in ["nope", nonexec.to_str().unwrap()] {
            match resolve_binary_with(Some(bad), dir, None) {
                Err(RcloneError::BinaryNotFound(p)) => assert_eq!(p, bad),
                other => panic!("{other:?}"),
            }
        }
        // Directories are not executables.
        assert!(resolve_binary_with(Some(dir), "", None).is_err());
    }

    #[test]
    fn resolve_binary_default_prefers_bundled_then_path() {
        let d = tempfile::tempdir().unwrap();
        let path_dir = d.path().join("pathdir");
        let app_dir = d.path().join("appdir");
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::create_dir_all(&app_dir).unwrap();
        let path_env = format!("/nonexistent:{}", path_dir.display());
        // Nothing anywhere.
        let exe = app_dir.join("gn-drive");
        match resolve_binary_with(None, &path_env, Some(&exe)) {
            Err(RcloneError::BinaryNotFound(p)) => assert_eq!(p, "rclone"),
            other => panic!("{other:?}"),
        }
        // PATH fallback (empty string explicit path behaves like None).
        write_exe(&path_dir, "rclone");
        assert_eq!(
            resolve_binary_with(Some(""), &path_env, Some(&exe)).unwrap(),
            format!("{}/rclone", path_dir.display())
        );
        // Bundled next to the executable wins.
        let bundled = write_exe(&app_dir, "rclone");
        assert_eq!(
            resolve_binary_with(None, &path_env, Some(&exe)).unwrap(),
            bundled.to_str().unwrap()
        );
    }

    #[test]
    fn bundled_binary_for_app_bundle_layout() {
        let d = tempfile::tempdir().unwrap();
        let macos = d.path().join("GN Drive.app/Contents/MacOS");
        let res = d.path().join("GN Drive.app/Contents/Resources");
        std::fs::create_dir_all(&macos).unwrap();
        std::fs::create_dir_all(&res).unwrap();
        let exe = macos.join("GNDrive");
        assert_eq!(bundled_binary_for(&exe), None);
        let in_macos = write_exe(&macos, "rclone");
        assert_eq!(
            bundled_binary_for(&exe).unwrap(),
            in_macos.to_str().unwrap()
        );
        // Resources has priority.
        let in_res = write_exe(&res, "rclone");
        assert_eq!(bundled_binary_for(&exe).unwrap(), in_res.to_str().unwrap());
        // A plain directory named MacOS outside Contents doesn't consult Resources.
        let plain = d.path().join("x/MacOS");
        std::fs::create_dir_all(d.path().join("x/Resources")).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        write_exe(&d.path().join("x/Resources"), "rclone");
        assert_eq!(bundled_binary_for(&plain.join("app")), None);
    }

    #[test]
    fn new_with_explicit_binary_and_not_found() {
        let d = tempfile::tempdir().unwrap();
        let bin = write_exe(d.path(), "fake-rclone");
        let c =
            RcloneClient::new(Some(bin.to_str().unwrap()), "/c.conf", &Logger::quiet()).unwrap();
        assert_eq!(c.binary, bin.to_str().unwrap());
        assert_eq!(c.config_path, "/c.conf");
        let e = RcloneClient::new(Some("/definitely/not/here"), "/c", &Logger::quiet())
            .err()
            .unwrap();
        assert_eq!(
            e.to_string(),
            "rclone: binary not found: /definitely/not/here"
        );
    }

    // ---- simple ops via FakeRunner ----

    #[test]
    fn version_takes_first_line() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["version"],
            Response::new()
                .stdout("rclone v1.70.0")
                .stdout("- os/version: darwin"),
        );
        assert_eq!(client(&fake).version().unwrap(), "rclone v1.70.0");
        let fail = Arc::new(FakeRunner::new());
        fail.on(&["version"], Response::new().exit(1).stderr("boom"));
        assert_eq!(
            client(&fail).version().unwrap_err().to_string(),
            "rclone version: boom"
        );
    }

    #[test]
    fn run_failure_prefers_stderr_else_stdout_and_truncates() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["mkdir"], Response::new().exit(1).stdout("from stdout"));
        let e = client(&fake).mkdir("r:x").unwrap_err();
        assert_eq!(
            e.to_string(),
            "rclone mkdir r:x --config /cfg/rclone.conf: from stdout"
        );
        let long = "e".repeat(600);
        fake.on(&["purge"], Response::new().exit(1).stderr(long));
        let msg = client(&fake).purge("r:x").unwrap_err().to_string();
        assert!(msg.ends_with(&format!("{}...(truncated)", "e".repeat(500))));
    }

    #[test]
    fn file_ops_args() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        c.mkdir("r:a").unwrap();
        c.purge("r:b").unwrap();
        c.delete_file("r:c/f").unwrap();
        c.delete_remote("old").unwrap();
        c.test_remote("t").unwrap();
        c.create_remote_non_interactive("n", "local", &["a=1".into(), "b=2".into()])
            .unwrap();
        let calls = fake.calls();
        let cfgp = ["--config", "/cfg/rclone.conf"];
        assert_eq!(
            calls[0],
            ["mkdir", "r:a"]
                .iter()
                .chain(&cfgp)
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(calls[1][..2], ["purge", "r:b"]);
        assert_eq!(calls[2][..2], ["deletefile", "r:c/f"]);
        assert_eq!(calls[3][..3], ["config", "delete", "old"]);
        assert_eq!(
            calls[4],
            [
                "lsd",
                "t:",
                "--config",
                "/cfg/rclone.conf",
                "--max-depth",
                "1"
            ]
        );
        assert_eq!(
            calls[5],
            [
                "config",
                "create",
                "n",
                "local",
                "a=1",
                "b=2",
                "--non-interactive",
                "--obscure",
                "--config",
                "/cfg/rclone.conf"
            ]
        );
    }

    #[test]
    fn list_files_validation_and_parsing() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        assert_eq!(
            c.list_files("  ").unwrap_err().to_string(),
            "rclone lsjson: path is required"
        );
        assert_eq!(
            c.list_files("relative/dir").unwrap_err().to_string(),
            "rclone lsjson: path must be absolute or remote:path"
        );
        assert_eq!(fake.call_count(), 0);

        fake.on(
            &["--log-level", "ERROR", "lsjson"],
            Response::new().stdout(
                r#"[{"Path":"a.txt","Name":"a.txt","Size":12,"MimeType":"text/plain","ModTime":"2025-01-01T00:00:00Z","IsDir":false,"ID":"x1"},{"Name":"sub","IsDir":true},{"Name":"nosize","Size":null}]"#,
            ),
        );
        let l = c.list_files(" r:dir ").unwrap();
        assert_eq!(l.len(), 3);
        assert_eq!(
            (l[0].name.as_str(), l[0].size, l[0].id.as_str()),
            ("a.txt", 12, "x1")
        );
        assert!(l[1].is_dir && l[1].size == 0 && l[1].path.is_empty());
        assert_eq!(l[2].size, 0);
        assert_eq!(
            fake.last_call().unwrap(),
            [
                "--log-level",
                "ERROR",
                "lsjson",
                "r:dir",
                "--config",
                "/cfg/rclone.conf",
                "--max-depth",
                "1"
            ]
        );
    }

    #[test]
    fn list_files_tolerates_garbage_and_stderr_notices() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        fake.on(&["--log-level"], Response::new().stdout("not json"));
        assert!(c.list_files("/x").unwrap().is_empty());
        let fake2 = Arc::new(FakeRunner::new());
        fake2.on(
            &["--log-level"],
            Response::new().stderr("NOTICE: something").stdout("[]"),
        );
        assert!(client(&fake2).list_files("/x").unwrap().is_empty());
        let fake3 = Arc::new(FakeRunner::new());
        fake3.on(
            &["--log-level"],
            Response::new().exit(3).stderr("directory not found"),
        );
        assert!(
            client(&fake3)
                .list_files("/x")
                .unwrap_err()
                .to_string()
                .contains("directory not found")
        );
    }

    #[test]
    fn list_files_for_pending_limit_and_guards() {
        let fake = Arc::new(FakeRunner::new());
        let items: Vec<String> = (0..10)
            .map(|i| format!(r#"{{"Path":"f{i}","Name":"f{i}","Size":1}}"#))
            .collect();
        fake.on(
            &["--log-level", "ERROR", "lsjson"],
            Response::new().stdout(format!("[{}]", items.join(","))),
        );
        let c = client(&fake);
        assert_eq!(c.list_files_for_pending("/d", 4).unwrap().len(), 4);
        assert_eq!(
            c.list_files_for_pending("/d", MAX_TRACKED_FILES)
                .unwrap()
                .len(),
            10
        );
        assert!(
            fake.last_call()
                .unwrap()
                .ends_with(&sv(&["--recursive", "--files-only"]))
        );
        let before = fake.call_count();
        assert!(c.list_files_for_pending("relative", 5).unwrap().is_empty());
        assert!(c.list_files_for_pending(" ", 5).unwrap().is_empty());
        assert_eq!(fake.call_count(), before);
    }

    #[test]
    fn about_parses_and_errors() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["about"],
            Response::new().stdout(r#"{"total":100,"used":40}"#),
        );
        let q = client(&fake).about("gd").unwrap();
        assert_eq!(
            q,
            QuotaInfo {
                used: 40,
                total: 100,
                free: 0
            }
        );
        assert_eq!(
            fake.last_call().unwrap(),
            ["about", "gd:", "--config", "/cfg/rclone.conf", "--json"]
        );
        let bad = Arc::new(FakeRunner::new());
        bad.on(&["about"], Response::new().stdout("nope"));
        assert_eq!(
            client(&bad).about("gd").unwrap_err().to_string(),
            "rclone about: parse error"
        );
        let failing = Arc::new(FakeRunner::new());
        failing.on(&["about"], Response::new().exit(1).stderr("no quota"));
        assert!(client(&failing).about("gd").is_err());
    }

    // ---- list_remotes ----

    #[test]
    fn list_remotes_with_types() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["listremotes"],
            Response::new()
                .stdout("gdrive:")
                .stdout("  local:  ")
                .stdout("")
                .stdout(":")
                .stdout("bare"),
        );
        fake.on(
            &["config", "dump"],
            Response::new().stdout(r#"{"gdrive":{"type":"drive","scope":"drive"},"local":{"type":"alias"},"x":{"nottype":1}}"#),
        );
        let r = client(&fake).list_remotes().unwrap();
        let got: Vec<(&str, &str)> = r
            .iter()
            .map(|r| (r.name.as_str(), r.r#type.as_str()))
            .collect();
        assert_eq!(got, [("gdrive", "drive"), ("local", "alias"), ("bare", "")]);
        assert_eq!(
            fake.calls()[0],
            ["listremotes", "--config", "/cfg/rclone.conf"]
        );
    }

    #[test]
    fn list_remotes_dump_failure_gives_empty_types() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["listremotes"], Response::new().stdout("a:"));
        fake.on(&["config", "dump"], Response::new().exit(1).stderr("bad"));
        let r = client(&fake).list_remotes().unwrap();
        assert_eq!(
            r,
            vec![Remote {
                name: "a".into(),
                r#type: String::new(),
                description: String::new()
            }]
        );
    }

    #[test]
    fn list_remotes_usage_error_is_empty_other_errors_propagate() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["listremotes"],
            Response::new()
                .exit(1)
                .stderr("Usage:\n  rclone listremotes"),
        );
        assert!(client(&fake).list_remotes().unwrap().is_empty());
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["listremotes"],
            Response::new().exit(1).stderr("Available commands: x"),
        );
        assert!(client(&fake).list_remotes().unwrap().is_empty());
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["listremotes"],
            Response::new().exit(1).stderr("permission denied"),
        );
        assert!(
            client(&fake)
                .list_remotes()
                .unwrap_err()
                .to_string()
                .contains("permission denied")
        );
    }

    #[test]
    fn create_remote_verified_rolls_back_on_probe_failure() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["lsd"], Response::new().exit(1).stderr("auth failed"));
        let e = client(&fake)
            .create_remote_verified("r", "drive", &[])
            .unwrap_err();
        assert!(e.to_string().contains("auth failed"));
        let cmds: Vec<String> = fake.calls().iter().map(|c| c[..2].join(" ")).collect();
        assert_eq!(cmds, ["config create", "lsd r:", "config delete"]);

        let ok = Arc::new(FakeRunner::new());
        client(&ok)
            .create_remote_verified("r", "local", &[])
            .unwrap();
        assert_eq!(ok.call_count(), 2);

        let create_fails = Arc::new(FakeRunner::new());
        create_fails.on(
            &["config", "create"],
            Response::new().exit(1).stderr("exists"),
        );
        assert!(
            client(&create_fails)
                .create_remote_verified("r", "local", &[])
                .is_err()
        );
        assert_eq!(create_fails.call_count(), 1);
    }

    // ---- wizard helpers / providers ----

    /// No credential may be an argument of any command.
    #[test]
    fn credentials_reach_rclone_without_an_argument() {
        let typed = ["p a`ss#;\"=ü%", "S3/secret+k#ey;=="];
        let schema = r#"[{"Name":"webdav","Options":[{"Name":"url"},{"Name":"user","Sensitive":true},{"Name":"pass","IsPassword":true},{"Name":"bearer_token","Sensitive":true}]}]"#;
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("rclone.conf");
        std::fs::write(&conf, "[old]\ntype = local").unwrap();
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["config", "providers"], Response::new().stdout(schema));
        let c = RcloneClient::with_runner(fake.clone(), &conf.to_string_lossy(), &Logger::quiet());
        let kvs = [
            format!("bearer_token={}", typed[1]),
            format!("pass={}", typed[0]),
            "url=http://x".to_string(),
            "user=me".to_string(),
        ];
        c.create_remote_privately("my nas", "webdav", &kvs).unwrap();
        for call in fake.calls() {
            assert!(!call.iter().any(|a| typed.iter().any(|t| a.contains(t))));
        }
        let update = fake.last_call().unwrap();
        assert_eq!(update[..4], ["config", "update", "my nas", "url=http://x"]);
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.starts_with("[old]\ntype = local\n[my nas]\ntype = webdav\n"));
        assert!(text.contains(&format!("bearer_token = `{}`\n", typed[1])));
        assert!(!text.contains(typed[0]), "stored as typed");
        // A name or value that would add a section of its own, and a duplicate.
        for (name, kv) in [
            ("a]\n[b", "pass=x"),
            ("b", "user=x\n[c]"),
            ("old", "pass=x"),
        ] {
            assert!(
                c.create_remote_privately(name, "webdav", &[kv.into()])
                    .is_err()
            );
        }
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), text);
        // A type with spaces in its name.
        c.create_remote_privately("gcs", "google cloud storage", &["pass=x".into()])
            .unwrap();
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.contains("[gcs]\ntype = google cloud storage\n"));
    }

    /// `gn-drive remote add` goes through here.
    #[test]
    fn verified_add_keeps_secrets_out_of_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("rclone.conf");
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["config", "providers"],
            Response::new()
                .stdout(r#"[{"Name":"sftp","Options":[{"Name":"host"},{"Name":"pass","IsPassword":true}]}]"#),
        );
        let c = RcloneClient::with_runner(fake.clone(), &conf.to_string_lossy(), &Logger::quiet());
        let kvs = ["host=h".to_string(), "pass=hunter2".to_string()];
        c.create_remote_verified("nas", "sftp", &kvs).unwrap();
        for call in fake.calls() {
            assert!(!call.iter().any(|a| a.contains("hunter2")), "{call:?}");
        }
        assert!(
            std::fs::read_to_string(&conf)
                .unwrap()
                .contains("[nas]\ntype = sftp\npass = ")
        );
        // rclone refusing the rest takes the account away again.
        std::fs::remove_file(&conf).unwrap();
        fake.on(&["config", "update"], Response::new().exit(1));
        assert!(c.create_remote_verified("nas", "sftp", &kvs).is_err());
        assert_eq!(
            fake.calls().last().unwrap()[..3],
            ["config", "delete", "nas"]
        );
    }

    #[test]
    fn obscure_is_undone_by_rclones_key_and_never_repeats() {
        assert_ne!(obscure("same"), obscure("same"));
        // 16 bytes in front of the text, in base64 without padding.
        assert_eq!(obscure("").len(), 22);
        assert_eq!(obscure(&"x".repeat(40)).len(), 75);
    }

    #[test]
    fn wizard_helpers_build_args_and_return_raw() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["config", "create"],
            Response::new().stdout(r#"{"State":"s1"}"#).exit(0),
        );
        let c = client(&fake);
        let r = c
            .create_remote_non_interactive("n", "drive", &["a=b".into()])
            .unwrap();
        assert_eq!(r.stdout, "{\"State\":\"s1\"}\n");
        assert_eq!(
            fake.last_call().unwrap(),
            [
                "config",
                "create",
                "n",
                "drive",
                "a=b",
                "--non-interactive",
                "--obscure",
                "--config",
                "/cfg/rclone.conf"
            ]
        );
        c.continue_remote_create("n", "drive", "st", "true", &[])
            .unwrap();
        assert_eq!(
            fake.last_call().unwrap(),
            [
                "config",
                "create",
                "n",
                "drive",
                "--continue",
                "--state",
                "st",
                "--non-interactive",
                "--obscure",
                "--config",
                "/cfg/rclone.conf"
            ]
        );
        assert_eq!(fake.envs(), [("RCLONE_RESULT".into(), "true".into())]);
        // Non-zero exit is reported, not raised.
        let f2 = Arc::new(FakeRunner::new());
        f2.on(&["config"], Response::new().exit(2).stderr("q"));
        let r = client(&f2).run_raw(&sv(&["config", "x"])).unwrap();
        assert_eq!((r.exit_code, r.stderr.as_str()), (2, "q\n"));
    }

    #[test]
    fn providers_parsing_and_errors() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["config", "providers"],
            Response::new().stdout(r#"[{"Name":"drive","Options":[]},{"Name":"s3"}]"#),
        );
        let p = client(&fake).providers().unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0]["Name"], "drive");
        let bad = Arc::new(FakeRunner::new());
        bad.on(&["config", "providers"], Response::new().stdout("{}"));
        assert_eq!(
            client(&bad).providers().unwrap_err().to_string(),
            "rclone config providers: invalid JSON output"
        );
        let fail = Arc::new(FakeRunner::new());
        fail.on(
            &["config", "providers"],
            Response::new().exit(1).stdout("only stdout"),
        );
        assert_eq!(
            client(&fail).providers().unwrap_err().to_string(),
            "rclone config providers: only stdout\n"
        );
    }

    // ---- sync via FakeRunner ----

    fn collect_progress() -> (Arc<Mutex<Vec<SyncStats>>>, impl Fn(SyncStats) + Send + Sync) {
        let store = Arc::new(Mutex::new(Vec::new()));
        let s2 = store.clone();
        (store, move |s| s2.lock().push(s))
    }

    #[test]
    fn sync_progress_from_json_stats() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["sync"],
            Response::new()
                .stderr(r#"{"level":"info","msg":"Copied (new)","object":"photo.jpg","size":9000}"#)
                .stderr(r#"{"level":"info","msg":"stats","stats":{"bytes":4500,"totalBytes":9000,"transfers":1,"totalTransfers":2,"checks":1,"totalChecks":2,"speed":123.0,"eta":1,"transferring":[{"name":"b.bin","size":5000,"bytes":100,"percentage":2,"speed":50}]}}"#)
                .stdout("2025/01/15 10:00:00 INFO  : ERRORS: 2")
                .stderr("plain stderr line"),
        );
        let (store, cb) = collect_progress();
        let res = client(&fake)
            .sync(&cfg(RcloneAction::Push), Some(&cb), None)
            .unwrap();
        assert_eq!(res.exit_code, 0);
        assert!(res.ended_at >= res.started_at && res.started_at > 0);
        assert_eq!((res.stats.bytes, res.stats.bytes_total), (4500, 9000));
        assert_eq!((res.stats.files, res.stats.files_total), (1, 2));
        assert_eq!(res.stats.speed, 123.0);
        assert_eq!(res.stats.errors, 2);
        assert!(res.stderr.contains("plain stderr line\n"));
        assert!(
            !res.stderr.contains("ERRORS: 2"),
            "stdout isn't captured in stderr"
        );
        let names: Vec<(&str, &str)> = res
            .stats
            .file_transfers
            .iter()
            .map(|f| (f.name.as_str(), f.status.as_str()))
            .collect();
        assert_eq!(
            names,
            [("photo.jpg", "completed"), ("b.bin", "transferring")]
        );

        let snaps = store.lock();
        assert_eq!(snaps[0].stage, "starting");
        assert!(snaps.len() >= 4);
        assert!(snaps.iter().any(
            |s| s.bytes == 4500 && s.file_transfers.iter().any(|f| f.status == "transferring")
        ));
        assert!(snaps.iter().all(|s| s.last_update > 0));
        // Args are the push command.
        let call = fake.calls().into_iter().find(|c| c[0] == "sync").unwrap();
        assert_eq!(call, c_args(&client(&fake), &cfg(RcloneAction::Push)));
    }

    fn c_args(c: &RcloneClient, cf: &SyncConfig) -> Vec<String> {
        c.build_args(cf).unwrap()
    }

    #[test]
    fn sync_seeds_pending_rows_from_listing() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["--log-level", "ERROR", "lsjson"],
            Response::new().stdout(r#"[{"Path":"p1.bin","Name":"p1.bin","Size":10},{"Path":"p2.bin","Name":"p2.bin","Size":20}]"#),
        );
        fake.on(
            &["sync"],
            Response::new()
                .stderr(r#"{"level":"info","msg":"stats","stats":{"totalTransfers":3}}"#),
        );
        // Make the sync wait until the seeder thread has delivered.
        let gate = Arc::new(AtomicBool::new(false));
        let g = gate.clone();
        let f2 = fake.clone();
        fake.set_line_hook(move |_, _, _| {
            let t = Instant::now();
            while f2.calls_for("lsjson").is_empty() && t.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(30));
            g.store(true, Ordering::SeqCst);
        });
        let res = client(&fake)
            .sync(&cfg(RcloneAction::Push), None, None)
            .unwrap();
        assert!(gate.load(Ordering::SeqCst));
        // lsjson targeted the source ("/src") for push.
        let ls = &fake.calls_for("lsjson")[0];
        assert_eq!(ls[3], "/src");
        // Seeded rows may or may not land before the run ends, but if present they are pending.
        for f in &res.stats.file_transfers {
            assert_eq!(f.status, "pending", "{f:?}");
        }
    }

    /// A command someone waits on ends when the server never answers.
    #[test]
    fn a_hung_short_command_is_ended() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["about"], Response::new().hang_until_cancelled());
        let mut c = client(&fake);
        c.set_answer_limit(Duration::from_millis(80));
        let started = Instant::now();
        let e = c.about("x").unwrap_err().to_string();
        assert!(e.contains("no answer"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn closing_stops_reads_waits_for_writes_and_refuses_more() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["about"], Response::new().hang_until_cancelled());
        fake.on(&["mkdir"], Response::new().hang_until_cancelled());
        let c = client(&fake);
        std::thread::scope(|sc| {
            let read = sc.spawn(|| c.about("x"));
            while fake.call_count() < 1 {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!c.is_writing());
            let started = Instant::now();
            c.close();
            assert!(read.join().unwrap().is_err());
            assert!(started.elapsed() < Duration::from_secs(3));
        });
        assert!(c.about("x").is_err());
        assert!(c.delete_remote("x").is_err());
        assert_eq!(fake.call_count(), 1, "nothing runs after a close");

        // A write is not cut short: `close` returns only once it has ended.
        let c = client(&fake);
        std::thread::scope(|sc| {
            let write = sc.spawn(|| c.mkdir("x:d"));
            while fake.call_count() < 2 {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(c.is_writing());
            c.close();
            assert!(!c.is_writing());
            let _ = write.join().unwrap();
        });
    }

    /// Adding an account is several commands; a close in the middle must not
    /// leave it half added.
    #[test]
    fn a_change_under_way_finishes_before_a_close() {
        let fake = Arc::new(FakeRunner::new());
        let c = client(&fake);
        std::thread::scope(|sc| {
            let change = c.hold_config().unwrap();
            let close = sc.spawn(|| c.close());
            while !c.jobs.close_asked() {
                std::thread::sleep(Duration::from_millis(1));
            }
            c.test_remote("x").unwrap();
            c.delete_remote("x").unwrap();
            assert!(!close.is_finished());
            drop(change);
            close.join().unwrap();
        });
        assert!(c.test_remote("x").is_err());
    }

    #[test]
    fn the_pending_listing_ends_with_its_run() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["--log-level", "ERROR", "lsjson"],
            Response::new().hang_until_cancelled(),
        );
        let f2 = fake.clone();
        fake.on(&["sync"], Response::new().stderr("working"));
        fake.set_line_hook(move |_, _, _| {
            while f2.calls_for("lsjson").is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let started = Instant::now();
        client(&fake)
            .sync(&cfg(RcloneAction::Push), None, None)
            .unwrap();
        // The fake gives up on its own after 5 s.
        assert!(started.elapsed() < Duration::from_secs(3), "not cancelled");
    }

    #[test]
    fn a_tree_listing_stops_once_it_has_enough_files() {
        let d = tempfile::tempdir().unwrap();
        let bin = script(
            d.path(),
            "endless",
            "echo '['; while :; do echo '{\"Path\":\"f\",\"Name\":\"f\"},'; done",
        );
        let c = RcloneClient::with_runner(
            Arc::new(ProcessRunner::new(&bin)),
            "/tmp/c.conf",
            &Logger::quiet(),
        );
        assert_eq!(c.list_files_for_pending("/d", 7).unwrap().len(), 7);
    }

    #[test]
    fn process_runner_run_until_ends_the_child() {
        let d = tempfile::tempdir().unwrap();
        let bin = script(d.path(), "slow", "exec sleep 30");
        let r = ProcessRunner::new(&bin);
        let token = CancellationToken::new();
        let started = Instant::now();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                token.cancel();
            });
            let out = r.run_until(&[], &[], &token).unwrap();
            assert_eq!(out.exit_code, libc::SIGTERM);
        });
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn sync_pull_seeds_from_dest() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["sync"], Response::new());
        let _ = client(&fake)
            .sync(&cfg(RcloneAction::Pull), None, None)
            .unwrap();
        // The seeder is detached; give it a moment only if it hasn't run yet.
        let t = Instant::now();
        while fake.calls_for("lsjson").is_empty() && t.elapsed() < Duration::from_millis(100) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Some(ls) = fake.calls_for("lsjson").first() {
            assert_eq!(ls[3], "r:dst");
        }
    }

    #[test]
    fn sync_nonzero_exit_message() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["sync"],
            Response::new().stderr("Failed to sync: boom").exit(7),
        );
        let c = client(&fake);
        let e = c.sync(&cfg(RcloneAction::Push), None, None).unwrap_err();
        assert!(!e.cancelled);
        assert_eq!(e.result.exit_code, 7);
        let expect = format!(
            "rclone {}: exit 7 (stderr: Failed to sync: boom\n)",
            c_args(&c, &cfg(RcloneAction::Push)).join(" ")
        );
        assert_eq!(e.message, expect);
        assert_eq!(e.to_string(), expect);
        assert!(e.result.stderr.contains("Failed to sync: boom"));
    }

    #[test]
    fn sync_failure_truncates_stderr_to_500() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["copy"], Response::new().stderr("z".repeat(800)).exit(1));
        let e = client(&fake)
            .sync(&cfg(RcloneAction::Copy), None, None)
            .unwrap_err();
        assert!(
            e.message
                .contains(&format!("{}...(truncated))", "z".repeat(500))),
            "{}",
            e.message
        );
    }

    #[test]
    fn sync_requires_endpoints() {
        let fake = Arc::new(FakeRunner::new());
        let e = client(&fake)
            .sync(&SyncConfig::default(), None, None)
            .unwrap_err();
        assert_eq!(
            e.message,
            "rclone sync: requires Source+Dest or remotes+paths"
        );
        assert_eq!(fake.call_count(), 0);
    }

    #[test]
    fn sync_spawn_failure_is_reported() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["sync"], Response::new().spawn_error("no such binary"));
        let e = client(&fake)
            .sync(&cfg(RcloneAction::Push), None, None)
            .unwrap_err();
        assert!(e.message.contains("no such binary"), "{}", e.message);
        assert!(!e.cancelled);
    }

    #[test]
    fn sync_cancellation_kills_and_reports_cancelled() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(
            &["sync"],
            Response::new()
                .stderr("{\"level\":\"info\",\"msg\":\"Listing\"}")
                .hang_until_cancelled(),
        );
        let token = CancellationToken::new();
        let t2 = token.clone();
        let (store, cb) = collect_progress();
        let c = client(&fake);
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            t2.cancel();
        });
        let e = c
            .sync(&cfg(RcloneAction::Push), Some(&cb), Some(&token))
            .unwrap_err();
        canceller.join().unwrap();
        assert!(e.cancelled);
        assert_eq!(e.message, "cancelled");
        assert!(store.lock().iter().any(|s| s.stage == "listing"));
    }

    #[test]
    fn sync_pre_cancelled_token() {
        let fake = Arc::new(FakeRunner::new());
        fake.on(&["sync"], Response::new().stderr("x"));
        let token = CancellationToken::new();
        token.cancel();
        let e = client(&fake)
            .sync(&cfg(RcloneAction::Push), None, Some(&token))
            .unwrap_err();
        assert!(e.cancelled);
    }

    #[test]
    fn sync_client_trait_object() {
        let fake = Arc::new(FakeRunner::new());
        let c: Arc<dyn SyncClient> = Arc::new(client(&fake));
        assert!(c.sync(&cfg(RcloneAction::Check), None, None).is_ok());
    }

    // ---- ProcessRunner with scripts (no rclone needed) ----

    fn script(dir: &Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn process_runner_run_and_streaming_split_lines() {
        let d = tempfile::tempdir().unwrap();
        let bin = script(
            d.path(),
            "r",
            "echo out1; echo err1 1>&2; printf 'out-partial'; echo 'a b' \"$1\" 1>&2; read x; echo \"stdin:[$x]\"; exit 3",
        );
        let r = ProcessRunner::new(&bin);
        assert_eq!(r.binary(), bin);
        let out = r.run(&sv(&["arg"])).unwrap();
        assert_eq!(out.exit_code, 3);
        assert_eq!(out.stdout, "out1\nout-partialstdin:[]\n");
        assert_eq!(out.stderr, "err1\na b arg\n");

        let lines = Mutex::new(Vec::new());
        let code = r
            .run_streaming(&sv(&["arg"]), None, &|k, l| {
                lines.lock().push((k, l.to_string()))
            })
            .unwrap();
        assert_eq!(code, 3);
        let lines = lines.into_inner();
        let so: Vec<&str> = lines
            .iter()
            .filter(|(k, _)| *k == StreamKind::Stdout)
            .map(|(_, l)| l.as_str())
            .collect();
        let se: Vec<&str> = lines
            .iter()
            .filter(|(k, _)| *k == StreamKind::Stderr)
            .map(|(_, l)| l.as_str())
            .collect();
        assert_eq!(so, ["out1", "out-partialstdin:[]"]);
        assert_eq!(se, ["err1", "a b arg"]);
    }

    #[test]
    fn process_runner_spawn_error() {
        let r = ProcessRunner::new("/definitely/missing/rclone");
        assert!(r.run(&[]).is_err());
        assert!(r.run_streaming(&[], None, &|_, _| {}).is_err());
    }

    #[test]
    fn process_runner_cancel_terminates_child() {
        let d = tempfile::tempdir().unwrap();
        let bin = script(d.path(), "slow", "echo started 1>&2; exec sleep 30");
        let r = ProcessRunner::new(&bin);
        let token = CancellationToken::new();
        let t2 = token.clone();
        let started = Instant::now();
        let code = r
            .run_streaming(&[], Some(&token), &|_, l| {
                if l == "started" {
                    t2.cancel();
                }
            })
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(code, libc::SIGTERM);
        assert!(token.is_cancelled());
    }

    #[test]
    fn process_runner_pre_cancelled_token_terminates() {
        let d = tempfile::tempdir().unwrap();
        let bin = script(d.path(), "slow", "exec sleep 30");
        let token = CancellationToken::new();
        token.cancel();
        let t = Instant::now();
        let code = ProcessRunner::new(&bin)
            .run_streaming(&[], Some(&token), &|_, _| {})
            .unwrap();
        assert!(t.elapsed() < Duration::from_secs(10));
        assert_eq!(code, libc::SIGTERM);
    }

    #[test]
    fn sync_with_scripted_binary_end_to_end() {
        let d = tempfile::tempdir().unwrap();
        let bin = script(
            d.path(),
            "rclone-json",
            r#"echo '{"level":"info","msg":"x","stats":{"bytes":2048,"totalBytes":4096,"transfers":3,"totalTransfers":6,"errors":0}}' 1>&2"#,
        );
        let c = RcloneClient::new(Some(&bin), "/c.conf", &Logger::quiet()).unwrap();
        let (store, cb) = collect_progress();
        let res = c
            .sync(
                &SyncConfig {
                    action: RcloneAction::Push,
                    source: "r:src".into(),
                    dest: "r:dst".into(),
                    ..Default::default()
                },
                Some(&cb),
                None,
            )
            .unwrap();
        assert!(!store.lock().is_empty());
        assert_eq!(
            (res.stats.bytes, res.stats.bytes_total, res.stats.files),
            (2048, 4096, 3)
        );
    }

    // ---- real rclone, local paths only ----

    fn system_rclone() -> Option<String> {
        RcloneClient::resolve_binary(None)
            .ok()
            .or_else(|| look_path_in("rclone", &std::env::var("PATH").unwrap_or_default()))
    }

    #[test]
    fn real_rclone_local_copy_and_version() {
        let Some(bin) = system_rclone() else {
            eprintln!("skipping: rclone not on PATH");
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let (src, dst) = (d.path().join("src"), d.path().join("dst"));
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();
        std::fs::write(src.join("sub/b.txt"), "world!").unwrap();
        let conf = d.path().join("rclone.conf");
        std::fs::write(&conf, "").unwrap();

        let c = RcloneClient::new(Some(&bin), conf.to_str().unwrap(), &Logger::quiet()).unwrap();
        assert!(c.version().unwrap().starts_with("rclone"));

        let (store, cb) = collect_progress();
        let res = c
            .sync(
                &SyncConfig {
                    action: RcloneAction::Copy,
                    source: src.to_str().unwrap().into(),
                    dest: dst.to_str().unwrap().into(),
                    ..Default::default()
                },
                Some(&cb),
                None,
            )
            .unwrap();
        assert_eq!(res.exit_code, 0);
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");
        assert_eq!(
            std::fs::read_to_string(dst.join("sub/b.txt")).unwrap(),
            "world!"
        );
        assert!(!store.lock().is_empty());

        let listed = c.list_files(dst.to_str().unwrap()).unwrap();
        let mut names: Vec<_> = listed.iter().map(|e| (e.name.clone(), e.is_dir)).collect();
        names.sort();
        assert_eq!(
            names,
            [("a.txt".to_string(), false), ("sub".to_string(), true)]
        );
        let rec = c.list_files_for_pending(dst.to_str().unwrap(), 10).unwrap();
        assert_eq!(rec.len(), 2);

        c.mkdir(dst.join("newdir").to_str().unwrap()).unwrap();
        c.delete_file(dst.join("a.txt").to_str().unwrap()).unwrap();
        assert!(!dst.join("a.txt").exists());
        c.purge(dst.join("sub").to_str().unwrap()).unwrap();
        assert!(!dst.join("sub").exists());

        // Failure path: missing source directory.
        let bad = c.sync(
            &SyncConfig {
                action: RcloneAction::Copy,
                source: d.path().join("missing").to_str().unwrap().into(),
                dest: dst.to_str().unwrap().into(),
                ..Default::default()
            },
            None,
            None,
        );
        let e = bad.unwrap_err();
        assert!(!e.cancelled);
        assert_ne!(e.result.exit_code, 0);
    }
}
