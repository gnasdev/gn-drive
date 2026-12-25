//! Cleaning up after a run that did not finish: files left short on the target
//! and two-way lock files whose process is gone.

use super::types::{FileEntry, ProfileFlags, RcloneAction, SyncConfig};
use chrono::DateTime;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

/// A target's clock may be behind ours by this much.
const CLOCK_SLACK_SECS: i64 = 600;

pub(super) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Present while an operation has a run that was not verified as clean. It
/// holds only times (or a count); the file name is a hash, so no path or
/// remote leaks.
pub(super) struct Marker {
    path: PathBuf,
}

/// When the unclean run started and, if this app saw it end, when it ended.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Window {
    pub(super) since: i64,
    pub(super) until: Option<i64>,
}

impl Marker {
    pub(super) fn new(config_path: &str, kind: &str, from: &str, to: &str) -> Marker {
        let digest = Sha256::digest(format!("{kind}\0{from}\0{to}").as_bytes());
        let name = hex(&digest[..16]);
        let dir = Path::new(config_path)
            .parent()
            .unwrap_or_else(|| Path::new("."));
        Marker {
            path: dir.join("unfinished").join(name),
        }
    }

    /// Where the names of files to send again are written. One per operation:
    /// two runs at once must not read each other's list.
    pub(super) fn list_path(&self) -> PathBuf {
        self.path.with_extension("files")
    }

    pub(super) fn window(&self) -> Option<Window> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let mut times = text.split_whitespace().map(|v| v.parse().ok());
        Some(Window {
            since: times.next()??,
            until: times.next().flatten(),
        })
    }

    /// Also true for a record a crash left empty.
    pub(super) fn is_set(&self) -> bool {
        self.path.exists()
    }

    pub(super) fn set(&self, w: Window) -> std::io::Result<()> {
        let end = w.until.map(|t| format!(" {t}")).unwrap_or_default();
        self.write(&format!("{}{end}", w.since))
    }

    /// A plain number kept under this name; 0 when there is none.
    pub(super) fn count(&self) -> u32 {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
    }

    pub(super) fn set_count(&self, n: u32) {
        let _ = self.write(&n.to_string());
    }

    fn write(&self, text: &str) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Atomic: a kill here must not leave the record empty.
        crate::crypto::write_atomic_0600(&self.path, text.as_bytes())
    }

    pub(super) fn clear(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Held by the one run that is writing between two places, in either
/// direction and in any process. Runs of the same two share their records, so
/// one that finished would otherwise remove the record of one still going.
/// The system releases it when the process dies.
///
/// `Ok(None)`: stopped while waiting. A lock file that cannot be made holds
/// nobody up.
pub(super) fn lock_pair(
    config_path: &str,
    a: &str,
    b: &str,
    stopped: impl Fn() -> bool,
    waiting: impl FnOnce(),
) -> Option<Option<File>> {
    let (a, b) = if a <= b { (a, b) } else { (b, a) };
    let path = Marker::new(config_path, "pair", a, b)
        .path
        .with_extension("lock");
    let open = || {
        std::fs::create_dir_all(path.parent()?).ok()?;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        options.open(&path).ok()
    };
    let Some(file) = open() else {
        return Some(None);
    };
    let mut waiting = Some(waiting);
    loop {
        match file.try_lock() {
            Ok(()) => return Some(Some(file)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(_)) => return Some(None),
        }
        if stopped() {
            return None;
        }
        if let Some(say) = waiting.take() {
            say();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `(data flows from, data flows to)` for a one-way action that can leave a
/// short file behind for good: one that skips newer or existing targets.
/// rclone writes local files under a temporary name, so a local target never
/// has a cut file, only a person's own edits. `--immutable` forbids changing
/// target files at all.
pub(super) fn guarded_direction<'a>(
    cfg: &SyncConfig,
    src: &'a str,
    dst: &'a str,
) -> Option<(&'a str, &'a str)> {
    let profile = cfg.profile.as_ref();
    if profile.is_some_and(|p| p.dry_run || p.immutable) {
        return None;
    }
    let skips = profile.is_some_and(|p| p.update_mode || p.ignore_existing);
    let (from, to) = match cfg.action {
        RcloneAction::Push => (src, dst),
        RcloneAction::Pull => (dst, src),
        RcloneAction::Copy | RcloneAction::Move if skips => (src, dst),
        _ => return None,
    };
    to.contains(':').then_some((from, to))
}

/// `(data flows from, data flows to)` for a run that writes files.
pub(super) fn data_direction<'a>(
    cfg: &SyncConfig,
    src: &'a str,
    dst: &'a str,
) -> Option<(&'a str, &'a str)> {
    if cfg.profile.as_ref().is_some_and(|p| p.dry_run) {
        return None;
    }
    match cfg.action {
        RcloneAction::Push | RcloneAction::Copy | RcloneAction::Move => Some((src, dst)),
        RcloneAction::Pull => Some((dst, src)),
        _ => None,
    }
}

/// The profile for finding cut files: the rules that choose by name stay,
/// rules that see only one side of a cut file (its size or age) do not.
pub(super) fn names_only(p: &ProfileFlags) -> ProfileFlags {
    let mut p = p.clone();
    p.exclude_if_present.clear();
    p.min_age.clear();
    p.max_age.clear();
    p.min_size.clear();
    p.max_size.clear();
    p
}

/// Filter rules that leave `held` alone on both sides, followed by the
/// profile's own. rclone applies every `--include` before any `--exclude`,
/// so all of them have to be `--filter` rules for ours to come first.
pub(super) fn holding_filters(p: &ProfileFlags, held: &[ShortFile]) -> Vec<String> {
    let literal = |name: &str| {
        let mut out = String::from("- /");
        for c in name.chars() {
            // rclone trims a rule, so a name that ends in a space needs it
            // spelled as a set.
            if c.is_whitespace() {
                out.extend(['[', c, ']']);
                continue;
            }
            if "\\*?[]{}".contains(c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    let mut rules: Vec<String> = Vec::new();
    for f in held {
        rules.push(literal(&f.target));
        if f.source != f.target {
            rules.push(literal(&f.source));
        }
    }
    let trimmed = |list: &[String]| -> Vec<String> {
        let all = list.iter().map(|s| s.trim().to_string());
        all.filter(|s| !s.is_empty()).collect()
    };
    let includes = trimmed(&p.includes);
    rules.extend(includes.iter().map(|v| format!("+ {v}")));
    rules.extend(trimmed(&p.excludes).iter().map(|v| format!("- {v}")));
    if !includes.is_empty() {
        rules.push("- **".to_string());
    }
    rules
        .into_iter()
        .flat_map(|r| ["--filter".to_string(), r])
        .collect()
}

/// What to run again, one whole sentence each: the window translates them.
pub(super) const KEPT_AFTER_PUSH: &str = "Some files were kept as they are because a push did not finish. Run the push again to finish them.";
/// A flow has no pull: the opposite direction is a connection the other way.
pub(super) const KEPT_AFTER_OPPOSITE: &str = "Some files were kept as they are because a sync the other way did not finish. Run that sync again to finish them.";
pub(super) const KEPT_AFTER_TWO_WAY: &str = "Some files were kept as they are because a two-way sync did not finish. Run the two-way sync again to finish them.";

/// A file was edited while a broken run was sending it.
pub(super) const KEPT_BOTH: &str = "Some files were edited while a run was unfinished, so both versions were kept. The edit has the file's name and the other copy ends in .conflict.";

/// What the run result says about the files it left alone.
pub(super) fn kept_notice(mut names: Vec<&str>, head: &str) -> String {
    const SHOWN: usize = 10;
    names.sort_unstable();
    let more = names.len().saturating_sub(SHOWN);
    names.truncate(SHOWN);
    let mut list = names.join(", ");
    if more > 0 {
        list.push_str(&format!(", +{more}"));
    }
    format!("{head} Kept: {list}")
}

/// A run after an unclean one may meet a file cut short on one side as a
/// "conflict". Until a run is clean, keep the losing copy instead of deleting
/// it: the loser can be the only complete one.
pub(super) fn keep_conflict_losers(cfg: &SyncConfig) -> SyncConfig {
    let mut cfg = cfg.clone();
    if let Some(p) = &mut cfg.profile
        && p.conflict_loser.trim().eq_ignore_ascii_case("delete")
    {
        p.conflict_loser = "num".to_string();
    }
    cfg
}

/// The profile for sending known files again: its limits and backups stay, the
/// rules that choose files do not apply to a list of names.
pub(super) fn resend_profile(p: &ProfileFlags) -> ProfileFlags {
    ProfileFlags {
        bandwidth: p.bandwidth.clone(),
        transfers: p.transfers,
        checkers: p.checkers,
        tps_limit: p.tps_limit,
        no_unicode_normalize: p.no_unicode_normalize,
        multi_thread_streams: p.multi_thread_streams,
        buffer_size: p.buffer_size.clone(),
        retries: p.retries,
        low_level_retries: p.low_level_retries,
        retries_sleep: p.retries_sleep.clone(),
        max_duration: p.max_duration.clone(),
        max_transfer: p.max_transfer.clone(),
        conn_timeout: p.conn_timeout.clone(),
        io_timeout: p.io_timeout.clone(),
        suffix: p.suffix.clone(),
        suffix_keep_extension: p.suffix_keep_extension,
        backup_dir: p.backup_dir.clone(),
        ..ProfileFlags::default()
    }
}

/// The path of a file inside a remote or folder.
pub(super) fn join_remote(root: &str, path: &str) -> String {
    let slash = if root.ends_with([':', '/']) { "" } else { "/" };
    format!("{root}{slash}{path}")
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

/// Which differences in spelling still mean the same file.
#[derive(Clone, Copy)]
pub(super) struct Names {
    /// Accents in another Unicode form, as rclone pairs names by default.
    pub(super) nfc: bool,
    pub(super) any_case: bool,
}

impl Names {
    fn key(self, name: &str) -> String {
        let name: String = if self.nfc {
            name.nfc().collect()
        } else {
            name.to_string()
        };
        if self.any_case {
            name.to_lowercase()
        } else {
            name
        }
    }
}

/// A file whose copy on the target is shorter. The two names differ when one
/// side spells accents in another Unicode form.
#[derive(Debug, PartialEq)]
pub(super) struct ShortFile {
    pub(super) source: String,
    pub(super) target: String,
    /// What the target holds.
    pub(super) size: i64,
}

/// Target files that are shorter than their source and, given a `window`, were
/// written during the unclean run: what a cut connection or a killed process
/// leaves behind. Also what an edit there can look like, so the content is
/// compared before use.
pub(super) fn short_files(
    source: &[FileEntry],
    target: &[FileEntry],
    window: Option<Window>,
    names: Names,
) -> Vec<ShortFile> {
    let exact: HashMap<&str, &FileEntry> = source.iter().map(|e| (e.path.as_str(), e)).collect();
    let folded: HashMap<String, &FileEntry> =
        source.iter().map(|e| (names.key(&e.path), e)).collect();
    let in_window = |t: i64| {
        window.is_none_or(|w| {
            t >= w.since - CLOCK_SLACK_SECS && w.until.is_none_or(|end| t <= end + CLOCK_SLACK_SECS)
        })
    };
    target
        .iter()
        // Unknown time: treat it as possibly ours.
        .filter(|t| {
            t.size >= 0
                && DateTime::parse_from_rfc3339(&t.mod_time)
                    .map_or(true, |d| in_window(d.timestamp()))
        })
        .filter_map(|t| {
            let same = exact.get(t.path.as_str()).copied();
            let s = same.or_else(|| folded.get(&names.key(&t.path)).copied())?;
            (t.size < s.size).then(|| ShortFile {
                source: s.path.clone(),
                target: t.path.clone(),
                size: t.size,
            })
        })
        .collect()
}

/// Files saved on `source` while the unclean run was going, whose copy on
/// `target` was written then too and is not older. A broken upload of the
/// earlier text looks like that, and so does the newer one: a push would skip
/// the edit and a pull would replace it. The content decides.
pub(super) fn edited_during(
    source: &[FileEntry],
    target: &[FileEntry],
    run: Window,
    source_is_local: bool,
    names: Names,
) -> Vec<(ShortFile, i64)> {
    let time = |e: &FileEntry| {
        DateTime::parse_from_rfc3339(&e.mod_time)
            .ok()
            .map(|d| d.timestamp())
    };
    // Our own clock needs no slack before the start; a server's does.
    let first = run.since - if source_is_local { 2 } else { CLOCK_SLACK_SECS };
    let last = run.until.map(|end| end + CLOCK_SLACK_SECS);
    let folded: HashMap<String, &FileEntry> =
        source.iter().map(|e| (names.key(&e.path), e)).collect();
    target
        .iter()
        .filter_map(|t| {
            let same = source.iter().find(|s| s.path == t.path);
            let s = same.or_else(|| folded.get(&names.key(&t.path)).copied())?;
            if t.size < 0 || s.size < 0 {
                return None;
            }
            // An unknown time cannot rule a file out.
            let saved = time(s);
            if saved.is_some_and(|at| at < first || last.is_some_and(|end| at > end)) {
                return None;
            }
            if let Some(written) = time(t)
                && (written < run.since - CLOCK_SLACK_SECS
                    || last.is_some_and(|end| written > end)
                    || saved.is_some_and(|at| written < at - CLOCK_SLACK_SECS))
            {
                return None;
            }
            let file = ShortFile {
                source: s.path.clone(),
                target: t.path.clone(),
                size: t.size,
            };
            Some((file, s.size))
        })
        .collect()
}

/// Files of `complete` that have no counterpart in `other`.
pub(super) fn missing_from(
    complete: &[FileEntry],
    other: &[FileEntry],
    names: Names,
) -> Vec<String> {
    let there: HashSet<String> = other.iter().map(|e| names.key(&e.path)).collect();
    complete
        .iter()
        .filter(|e| !there.contains(&names.key(&e.path)))
        .map(|e| e.path.clone())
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

    const SAME: Names = Names {
        nfc: true,
        any_case: false,
    };
    const EXACT: Names = Names {
        nfc: false,
        any_case: false,
    };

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
        let open = Window { since, until: None };
        assert_eq!(names(short_files(&src, &dst, Some(open), SAME)), ["cut"]);
        // Written long after the run was seen to end: someone else's edit.
        let ended = Window {
            since: since - 7200,
            until: Some(since - 3600),
        };
        assert!(short_files(&src, &dst, Some(ended), SAME).is_empty());
        // A re-sync looks at every shorter file.
        let all = names(short_files(&src, &dst, None, SAME));
        assert_eq!(all, ["cut", "edited-before"]);
    }

    fn names(files: Vec<ShortFile>) -> Vec<String> {
        files.into_iter().map(|f| f.target).collect()
    }

    #[test]
    fn a_name_spelled_in_another_unicode_form_is_the_same_file() {
        let src = [entry("tie\u{302}\u{301}ng", 100, "2026-01-01T00:00:00Z")];
        let dst = [entry("ti\u{1ebf}ng", 40, "2026-01-01T00:00:00Z")];
        let found = short_files(&src, &dst, None, SAME);
        assert_eq!(found[0].source, src[0].path);
        assert_eq!(found[0].target, dst[0].path);
        assert!(short_files(&src, &dst, None, EXACT).is_empty());
    }

    #[test]
    fn a_held_name_is_taken_literally() {
        let held = [ShortFile {
            source: "a[1]{x}*? ".into(),
            target: "a[1]{x}*? ".into(),
            size: 1,
        }];
        assert_eq!(
            holding_filters(&ProfileFlags::default(), &held),
            ["--filter", r"- /a\[1\]\{x\}\*\?[ ]"]
        );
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
