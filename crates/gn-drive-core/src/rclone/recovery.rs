//! Cleaning up after a run that did not finish: files left short on the target
//! and two-way lock files whose process is gone.

use super::types::{FileEntry, ProfileFlags, RcloneAction, SyncConfig};
use chrono::DateTime;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A target's clock may be behind ours by this much.
const CLOCK_SLACK_SECS: i64 = 600;

pub(super) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Present while an operation has a run that was not verified as clean. It
/// holds only a time; the file name is a hash, so no path or remote leaks.
pub(super) struct Marker {
    path: PathBuf,
}

impl Marker {
    pub(super) fn new(config_path: &str, from: &str, to: &str) -> Marker {
        let digest = Sha256::digest(format!("{from}\0{to}").as_bytes());
        let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        let dir = Path::new(config_path)
            .parent()
            .unwrap_or_else(|| Path::new("."));
        Marker {
            path: dir.join("unfinished").join(name),
        }
    }

    pub(super) fn since(&self) -> Option<i64> {
        std::fs::read_to_string(&self.path)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub(super) fn set(&self, since: i64) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.path, since.to_string())
    }

    pub(super) fn clear(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `(data flows from, data flows to)` for a one-way action that can leave a
/// short file behind for good: one that skips newer or existing targets.
pub(super) fn guarded_direction<'a>(
    cfg: &SyncConfig,
    src: &'a str,
    dst: &'a str,
) -> Option<(&'a str, &'a str)> {
    let profile = cfg.profile.as_ref();
    if profile.is_some_and(|p| p.dry_run) {
        return None;
    }
    let skips = profile.is_some_and(|p| p.update_mode || p.ignore_existing);
    match cfg.action {
        RcloneAction::Push => Some((src, dst)),
        RcloneAction::Pull => Some((dst, src)),
        RcloneAction::Copy | RcloneAction::Move if skips => Some((src, dst)),
        _ => None,
    }
}

/// Listing flags so only files the run itself would handle are compared. Size
/// and age rules are applied to the source only: a short target has its own.
pub(super) fn filter_flags(p: &ProfileFlags, source: bool) -> Vec<String> {
    let mut f = Vec::new();
    let mut kv = |flag: &str, val: &str| {
        if !val.trim().is_empty() {
            f.push(flag.to_string());
            f.push(val.trim().to_string());
        }
    };
    p.includes.iter().for_each(|v| kv("--include", v));
    p.excludes.iter().for_each(|v| kv("--exclude", v));
    kv("--exclude-if-present", &p.exclude_if_present);
    if p.max_depth > 0 {
        kv("--max-depth", &p.max_depth.to_string());
    }
    if source {
        kv("--min-age", &p.min_age);
        kv("--max-age", &p.max_age);
        kv("--min-size", &p.min_size);
        kv("--max-size", &p.max_size);
    }
    f
}

/// Target files that are shorter than their source and were written after
/// `since`: what a cut connection or a killed process leaves behind.
pub(super) fn short_files(source: &[FileEntry], target: &[FileEntry], since: i64) -> Vec<String> {
    let sizes: HashMap<&str, i64> = source.iter().map(|e| (e.path.as_str(), e.size)).collect();
    target
        .iter()
        .filter(|t| {
            let written = DateTime::parse_from_rfc3339(&t.mod_time)
                .map(|d| d.timestamp())
                // Unknown time: treat it as possibly ours.
                .unwrap_or(i64::MAX);
            t.size >= 0
                && sizes.get(t.path.as_str()).is_some_and(|s| t.size < *s)
                && written >= since - CLOCK_SLACK_SECS
        })
        .map(|t| t.path.clone())
        .collect()
}

/// If bisync refused to start because of a lock file whose process no longer
/// exists, remove it and say so. A live (or unreadable) lock is left alone.
pub(super) fn remove_dead_lock(stderr: &str) -> bool {
    let Some(path) = stderr.lines().find_map(lock_path) else {
        return false;
    };
    let path = Path::new(&path);
    let Some(pid) = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v["PID"]
                .as_str()
                .and_then(|s| s.parse::<i32>().ok())
                .or_else(|| v["PID"].as_i64().and_then(|n| i32::try_from(n).ok()))
        })
        .filter(|pid| *pid > 0)
    else {
        return false;
    };
    // SAFETY: signal 0 only asks whether the process exists.
    let gone = unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    gone && std::fs::remove_file(path).is_ok()
}

/// The lock file a log line names. rclone colours the message even in its JSON
/// log, so decode it and drop the escape codes before reading the path.
fn lock_path(line: &str) -> Option<String> {
    const MARK: &str = "prior lock file found: ";
    let decoded = serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v["msg"].as_str().map(str::to_string));
    let mut text = String::new();
    let mut chars = decoded.as_deref().unwrap_or(line).chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else {
            text.push(c);
        }
    }
    let rest = &text[text.find(MARK)? + MARK.len()..];
    Some(rest[..rest.find(".lck")? + 4].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, size: i64, mod_time: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            size,
            mod_time: mod_time.into(),
            ..FileEntry::default()
        }
    }

    #[test]
    fn only_short_files_written_since_the_run_are_resent() {
        let since = DateTime::parse_from_rfc3339("2026-05-01T12:00:00Z")
            .unwrap()
            .timestamp();
        let src = [
            entry("cut", 100, "2026-01-01T00:00:00Z"),
            entry("edited-before", 100, "2026-01-01T00:00:00Z"),
            entry("longer", 100, "2026-01-01T00:00:00Z"),
            entry("same", 100, "2026-01-01T00:00:00Z"),
        ];
        let dst = [
            entry("cut", 40, "2026-05-01T12:00:05Z"),
            entry("edited-before", 40, "2026-04-01T00:00:00Z"),
            entry("longer", 140, "2026-05-01T12:00:05Z"),
            entry("same", 100, "2026-05-01T12:00:05Z"),
            entry("only-on-target", 1, "2026-05-01T12:00:05Z"),
        ];
        assert_eq!(short_files(&src, &dst, since), ["cut"]);
    }

    #[test]
    fn a_lock_is_removed_only_when_its_process_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("a..b.lck");
        let message = format!(
            "Failed to bisync: prior lock file found: {}",
            lock.display()
        );
        std::fs::write(&lock, format!(r#"{{"PID":"{}"}}"#, std::process::id())).unwrap();
        assert!(!remove_dead_lock(&message));
        std::fs::write(&lock, "not json").unwrap();
        assert!(!remove_dead_lock(&message));
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        std::fs::write(&lock, format!(r#"{{"PID":"{pid}"}}"#)).unwrap();
        let coloured = serde_json::json!({"level": "error", "msg": format!(
            "\u{1b}[31mFailed to bisync: prior lock file found: \u{1b}[36m{}\u{1b}[0m\nTip: x", lock.display()
        )});
        assert!(remove_dead_lock(&coloured.to_string()));
        assert!(!lock.exists());
    }
}
