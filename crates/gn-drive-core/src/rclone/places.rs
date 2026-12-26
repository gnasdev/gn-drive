//! Where a path given to rclone really is, so that two runs, or the two sides
//! of one run, can be told to be the same folder or one inside the other.
//! rclone compares the names it is given: a symlink, or an account of type
//! `local`, hides that one folder is inside the other, and a mirror then
//! deletes its own source.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

/// An account that wraps another one can wrap an account that wraps…
const MAX_WRAPS: usize = 8;

/// One folder: a key for it and for each folder above it, outermost first.
/// Keys are hashes, so a list of running syncs on disk holds no path.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Place {
    keys: Vec<String>,
    /// Set for an account that hides names (`crypt` and the like): `keys` is
    /// then the folder it lives in, and this is the place inside the account.
    inside: Option<Vec<String>>,
    whole_disk: bool,
}

impl Place {
    fn new(root: &str, parts: &[String]) -> Place {
        Place {
            keys: chain(root, parts),
            inside: None,
            whole_disk: root == LOCAL && is_disk(parts),
        }
    }

    /// The same folder, or one inside the other.
    pub(super) fn overlaps(&self, other: &Place) -> bool {
        if let (Some(a), Some(b)) = (&self.inside, &other.inside)
            && a.first() == b.first()
        {
            return nested(a, b);
        }
        nested(&self.keys, &other.keys)
    }

    fn encode(&self) -> String {
        let inside = self.inside.as_deref().unwrap_or_default();
        format!("{}|{}", self.keys.join(","), inside.join(","))
    }

    fn decode(text: &str) -> Option<Place> {
        let (keys, inside) = text.split_once('|')?;
        let list = |s: &str| s.split(',').map(str::to_string).collect::<Vec<_>>();
        (!keys.is_empty()).then(|| Place {
            keys: list(keys),
            inside: (!inside.is_empty()).then(|| list(inside)),
            whole_disk: false,
        })
    }
}

const LOCAL: &str = "/";

pub(crate) const WHOLE_DISK: &str = "A folder of this sync is not chosen, or is the whole disk (/). \
    Choose a folder, then run it again.";

fn nested(a: &[String], b: &[String]) -> bool {
    match (a.last(), b.last()) {
        (Some(x), Some(y)) => a.contains(y) || b.contains(x),
        _ => false,
    }
}

/// `/` and the volume macOS mounts below it with the same files.
fn is_disk(parts: &[String]) -> bool {
    parts.is_empty() || parts == ["system", "volumes", "data"]
}

fn chain(root: &str, parts: &[String]) -> Vec<String> {
    let mut hash = Sha256::new();
    hash.update(root.as_bytes());
    let mut keys = vec![super::recovery::hex(&hash.clone().finalize()[..12])];
    for part in parts {
        hash.update(b"\0");
        hash.update(part.as_bytes());
        keys.push(super::recovery::hex(&hash.clone().finalize()[..12]));
    }
    keys
}

/// Capitals and accents are compared the way macOS finds a file: two names it
/// takes for one must not pass for two folders.
fn part(name: &str) -> String {
    name.nfc().collect::<String>().to_lowercase()
}

/// The parts of a path, with `.`, `..` and doubled slashes resolved by name
/// alone, as rclone does before it looks at the disk.
fn clean(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts
}

/// The folder behind every symlink on the way. What does not exist yet is
/// taken by name.
fn real_parts(path: &str) -> Vec<String> {
    let whole: PathBuf = Path::new("/").join(clean(path).join("/"));
    let (mut at, mut rest) = (whole.as_path(), Vec::new());
    let real = loop {
        if let Ok(real) = at.canonicalize() {
            break real;
        }
        match (at.parent(), at.file_name()) {
            (Some(up), Some(name)) => {
                rest.push(name.to_os_string());
                at = up;
            }
            _ => break PathBuf::from("/"),
        }
    };
    let names = real.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_os_string()),
        _ => None,
    });
    names
        .chain(rest.into_iter().rev())
        .map(|n| part(&n.to_string_lossy()))
        .collect()
}

/// `(account, path)`; `None` for a path on this computer. The account keeps
/// its options (`name,opt=value`) and, for `:type:path`, its leading colon.
fn split(path: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    for (i, c) in path.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') if path[..i].contains(',') => quote = Some(c),
            (None, '/') if !path[..i].contains(',') => return None,
            (None, ':') if i > 0 => return Some((&path[..i], &path[i + 1..])),
            _ => {}
        }
    }
    None
}

/// The accounts in `rclone.conf`. An encrypted file reads as no accounts:
/// every name is then a place of its own.
fn accounts(config_path: &str) -> HashMap<String, HashMap<String, String>> {
    let text = std::fs::read_to_string(config_path).unwrap_or_default();
    let mut all: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut name = None;
    for line in text.lines().map(str::trim) {
        if let Some(n) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            name = Some(n.to_string());
            all.entry(n.to_string()).or_default();
        } else if let (Some(n), Some((k, v))) = (&name, line.split_once('='))
            && !line.starts_with(['#', ';'])
            && let Some(section) = all.get_mut(n)
        {
            section.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    all
}

/// A path on this computer that depends on where the app was started from:
/// a window opened from the Finder runs in "/", so "." would be the disk.
#[derive(Debug, PartialEq)]
pub(super) struct Relative(pub(super) String);

/// Every folder `path` stands for. More than one for an account that joins
/// several.
pub(super) fn resolve(config_path: &str, path: &str) -> Result<Vec<Place>, Relative> {
    let accounts = if split(path).is_some() {
        accounts(config_path)
    } else {
        HashMap::new()
    };
    resolve_in(&accounts, path, MAX_WRAPS)
}

fn resolve_in(
    accounts: &HashMap<String, HashMap<String, String>>,
    path: &str,
    wraps: usize,
) -> Result<Vec<Place>, Relative> {
    let Some((account, rest)) = split(path) else {
        if !path.starts_with('/') {
            return Err(Relative(path.to_string()));
        }
        return Ok(vec![Place::new(LOCAL, &real_parts(path))]);
    };
    let (name, options) = account.split_once(',').unwrap_or((account, ""));
    let empty = HashMap::new();
    let section = accounts.get(name).unwrap_or(&empty);
    // `:local:/path` names the type itself.
    let kind = name
        .strip_prefix(':')
        .or(section.get("type").map(String::as_str))
        .unwrap_or("");
    let value = |key: &str| {
        let given = options.split(',').filter_map(|o| o.split_once('='));
        let given = given.rev().find(|(k, _)| *k == key);
        given
            .map(|(_, v)| v.trim_matches(['"', '\'']).to_string())
            .or_else(|| section.get(key).cloned())
            .filter(|v| !v.is_empty())
    };
    let parts: Vec<String> = clean(rest).into_iter().map(part).collect();
    let own = || Place::new(account, &parts);
    if wraps == 0 {
        return Ok(vec![own()]);
    }
    if kind == "local" {
        return resolve_in(accounts, rest, wraps - 1).map_err(|_| Relative(path.to_string()));
    }
    if kind == "alias"
        && let Some(target) = value("remote")
    {
        let slash = if target.ends_with([':', '/']) || rest.is_empty() {
            ""
        } else {
            "/"
        };
        return resolve_in(accounts, &format!("{target}{slash}{rest}"), wraps - 1);
    }
    // Accounts that keep their files in another one, under other names or in
    // several places.
    let below: Vec<String> = match (value("remote"), value("upstreams")) {
        (Some(remote), _) => vec![remote],
        (None, Some(list)) => list
            .split_whitespace()
            .map(|u| u.trim_matches('"'))
            // `combine` writes `folder=remote:path`, `union` `remote:path:ro`.
            .map(|u| u.split_once('=').map_or(u, |(_, r)| r))
            .map(|u| {
                [":ro", ":nc", ":writeback"]
                    .iter()
                    .find_map(|s| u.strip_suffix(s))
                    .unwrap_or(u)
                    .to_string()
            })
            .collect(),
        _ => return Ok(vec![own()]),
    };
    let mut places = Vec::new();
    for remote in below {
        for mut place in resolve_in(accounts, &remote, wraps - 1)? {
            place.inside = Some(chain(account, &parts));
            place.whole_disk = false;
            places.push(place);
        }
    }
    Ok(places)
}

pub(super) fn any_overlap(a: &[Place], b: &[Place]) -> bool {
    a.iter().any(|x| b.iter().any(|y| x.overlaps(y)))
}

pub(super) fn whole_disk(places: &[Place]) -> bool {
    places.iter().any(|p| p.whole_disk)
}

/// Whether the two names alone show that one side is inside the other. rclone
/// sees that itself, and allows it when a filter keeps the two apart.
pub(crate) fn nested_by_name(a: &str, b: &str) -> bool {
    let names = |p: &str| {
        let (account, rest) = split(p).unwrap_or((LOCAL, p));
        let parts: Vec<String> = clean(rest).into_iter().map(part).collect();
        chain(account, &parts)
    };
    nested(&names(a), &names(b))
}

/// What a run touches.
#[derive(Debug, Default)]
pub(super) struct Use {
    pub(super) reads: Vec<Place>,
    pub(super) writes: Vec<Place>,
}

impl Use {
    fn conflicts(&self, other: &Use) -> bool {
        any_overlap(&self.writes, &other.writes)
            || any_overlap(&self.writes, &other.reads)
            || any_overlap(&self.reads, &other.writes)
    }

    fn encode(&self) -> String {
        let lines = |kind, places: &[Place]| -> String {
            let line = |p: &Place| format!("{kind} {}\n", p.encode());
            places.iter().map(line).collect()
        };
        lines('r', &self.reads) + &lines('w', &self.writes)
    }

    /// `None`: not written by this version.
    fn decode(text: &str) -> Option<Use> {
        let mut used = Use::default();
        for line in text.lines() {
            let (kind, place) = line.split_once(' ')?;
            let place = Place::decode(place)?;
            match kind {
                "r" => used.reads.push(place),
                "w" => used.writes.push(place),
                _ => return None,
            }
        }
        Some(used)
    }
}

/// A run on the list of running syncs. The entry's lock says it is alive: the
/// system releases it when the process dies.
pub(super) struct Held {
    path: PathBuf,
    _file: File,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_file(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    options.open(path).ok()
}

/// Wait until no run, in any process, writes a folder this one reads or
/// writes, or reads one it writes. Then hold its folders until the value is
/// dropped. A run holds nothing while it waits, so runs cannot block each
/// other for good.
///
/// `Ok(None)`: a list that cannot be written holds nobody up.
/// `Err(())`: stopped while waiting.
pub(super) fn hold(
    config_path: &str,
    used: &Use,
    stopped: impl Fn() -> bool,
    waiting: impl FnOnce(),
) -> Result<Option<Held>, ()> {
    let dir = Path::new(config_path)
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("running");
    let mut waiting = Some(waiting);
    loop {
        if stopped() {
            return Err(());
        }
        match try_hold(&dir, used) {
            Turn::Mine(held) => return Ok(Some(held)),
            Turn::NoList => return Ok(None),
            Turn::Wait => {}
        }
        if let Some(say) = waiting.take() {
            say();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

enum Turn {
    Mine(Held),
    Wait,
    NoList,
}

fn try_hold(dir: &Path, used: &Use) -> Turn {
    // One run at a time reads and changes the list.
    if std::fs::create_dir_all(dir).is_err() {
        return Turn::NoList;
    }
    let Some(gate) = lock_file(&dir.join("list.lock")) else {
        return Turn::NoList;
    };
    match gate.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Turn::Wait,
        Err(TryLockError::Error(_)) => return Turn::NoList,
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "run") {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        if file.try_lock().is_ok() {
            // Its process is gone.
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if Use::decode(&text).is_none_or(|other| other.conflicts(used)) {
            return Turn::Wait;
        }
    }
    let path = dir.join(format!("{}.run", uuid::Uuid::new_v4()));
    let Some(file) = lock_file(&path) else {
        return Turn::NoList;
    };
    if file.try_lock().is_err() || std::fs::write(&path, used.encode()).is_err() {
        let _ = std::fs::remove_file(&path);
        return Turn::NoList;
    }
    Turn::Mine(Held { path, _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct World {
        dir: tempfile::TempDir,
        conf: String,
    }

    impl World {
        fn new(conf: &str) -> World {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rclone.conf");
            let root = dir.path().to_str().unwrap();
            std::fs::write(&path, conf.replace("$T", root)).unwrap();
            let conf = path.to_str().unwrap().to_string();
            World { dir, conf }
        }
        fn at(&self, path: &str) -> Vec<Place> {
            let path = path.replace("$T", self.dir.path().to_str().unwrap());
            resolve(&self.conf, &path).unwrap()
        }
        fn overlap(&self, a: &str, b: &str) -> bool {
            let (ab, ba) = (
                any_overlap(&self.at(a), &self.at(b)),
                any_overlap(&self.at(b), &self.at(a)),
            );
            assert_eq!(ab, ba, "{a} / {b}");
            ab
        }
    }

    const CONF: &str = "[al]\ntype = alias\nremote = $T/box\n[lo]\ntype = local\n\
        [gd]\ntype = drive\n[sub]\ntype = alias\nremote = gd:work\n\
        [cr]\ntype = crypt\nremote = gd:secret\n\
        [un]\ntype = union\nupstreams = gd:u1 $T/u2:ro\n\
        [loop]\ntype = alias\nremote = loop:x\n";

    #[test]
    fn folders_are_told_apart_and_nested_ones_are_not() {
        let w = World::new(CONF);
        std::fs::create_dir_all(w.dir.path().join("box/in")).unwrap();
        std::os::unix::fs::symlink(w.dir.path().join("box/in"), w.dir.path().join("link")).unwrap();
        for (a, b) in [
            ("$T/box", "$T/box/"),
            ("$T/box", "$T/box/in/deep"),
            ("$T/BOX", "$T/box/new"),
            ("$T/link", "$T/box"),
            ("$T/link/not/there", "$T/box/in"),
            ("al:in", "$T/box/in"),
            ("al:", "lo:$T/box/x"),
            (":local:$T/box", "$T/box"),
            ("sub:", "gd:work/2026"),
            ("gd:", "gd:anything"),
            ("cr:a", "cr:a/b"),
            ("cr:a", "gd:secret/xyz"),
            ("cr:a", "gd:"),
            ("un:x", "gd:u1"),
            ("un:x", "$T/u2/x"),
            ("$T/a//b/../c", "$T/a/c"),
            ("$T/Ca\u{0301}", "$T/C\u{00e1}/x"),
        ] {
            assert!(w.overlap(a, b), "{a} and {b} overlap");
        }
        for (a, b) in [
            ("$T/box", "$T/box2"),
            ("$T/a/x", "$T/b/x"),
            ("gd:a", "gd:ab"),
            ("gd:a", "other:a"),
            ("cr:a", "cr:b"),
            ("cr:a", "gd:work"),
            ("$T/box", "gd:box"),
        ] {
            assert!(!w.overlap(a, b), "{a} and {b} are apart");
        }
        // Does not go round for ever.
        assert_eq!(w.at("loop:").len(), 1);
    }

    #[test]
    fn the_whole_disk_is_found_behind_other_names() {
        let w = World::new("[lo]\ntype = local\n[root]\ntype = alias\nremote = /\n");
        std::os::unix::fs::symlink("/", w.dir.path().join("disk")).unwrap();
        for p in [
            "/", "//", "/a/..", "$T/disk", "$T/disk/", "lo:/", "root:", ":local:/",
        ] {
            assert!(whole_disk(&w.at(p)), "{p}");
        }
        for p in ["/Users", "$T", "root:tmp", "gd:", "gd:/"] {
            assert!(!whole_disk(&w.at(p)), "{p}");
        }
    }

    #[test]
    fn a_path_that_depends_on_the_working_folder_is_not_a_place() {
        let w = World::new("[lo]\ntype = local\n[here]\ntype = alias\nremote = docs\n");
        for p in [
            "", ".", "..", "docs", "~", "~/docs", "lo:", "lo:docs", "here:x", ":local:",
        ] {
            assert!(resolve(&w.conf, p).is_err(), "{p:?}");
        }
    }

    #[test]
    fn an_account_name_is_read_as_rclone_reads_it() {
        assert_eq!(split("gd:a/b"), Some(("gd", "a/b")));
        assert_eq!(split("/a/b:c"), None);
        assert_eq!(split("a/b:c"), None);
        assert_eq!(split(":local:/x"), Some((":local", "/x")));
        assert_eq!(
            split("s,url=\"http://h:1/x\":p"),
            Some(("s,url=\"http://h:1/x\"", "p"))
        );
    }

    #[test]
    fn only_runs_that_write_what_another_uses_wait() {
        let w = World::new("");
        let used = |reads: &[&str], writes: &[&str]| Use {
            reads: reads.iter().flat_map(|p| w.at(p)).collect(),
            writes: writes.iter().flat_map(|p| w.at(p)).collect(),
        };
        let hold = |u: &Use| {
            let tries = std::cell::Cell::new(0);
            let stop = || {
                tries.set(tries.get() + 1);
                tries.get() > 2
            };
            super::hold(&w.conf, u, stop, || {}).ok().flatten()
        };
        let first = hold(&used(&["$T/a"], &["$T/b"])).expect("nothing is running");
        assert!(hold(&used(&["$T/b/sub"], &["$T/c"])).is_none(), "a chain");
        assert!(hold(&used(&["$T/c"], &["$T"])).is_none(), "a parent");
        assert!(hold(&used(&["$T/b"], &[])).is_none(), "a reader");
        assert!(hold(&used(&["$T/c"], &["$T/a/x"])).is_none(), "its source");
        assert!(hold(&used(&["$T/a"], &["$T/d"])).is_some(), "both read a");
        // No path is on disk.
        let entry = std::fs::read_dir(w.dir.path().join("running")).unwrap();
        let entry = entry.flatten().map(|e| e.path());
        let entry = entry.filter(|p| p.extension().is_some_and(|e| e == "run"));
        let text = std::fs::read_to_string(entry.last().unwrap()).unwrap();
        let name = w.dir.path().file_name().unwrap().to_str().unwrap();
        assert!(!text.contains(name), "{text}");
        drop(first);
        assert!(hold(&used(&["$T/b/sub"], &["$T/c"])).is_some());
        // Left by a process that was killed: nobody holds its lock.
        let dead = w.dir.path().join("running/dead.run");
        std::fs::write(&dead, used(&[], &["$T"]).encode()).unwrap();
        assert!(hold(&used(&["$T/b"], &["$T/c"])).is_some());
        assert!(!dead.exists());
    }

    fn cases(default: u32) -> proptest::test_runner::Config {
        let set = std::env::var("GN_DRIVE_PROPTEST_CASES").ok();
        proptest::test_runner::Config {
            cases: set.and_then(|v| v.parse().ok()).unwrap_or(default),
            ..Default::default()
        }
    }

    /// Any two ways of writing a folder, through links, accounts, capitals,
    /// `.` and `..`, overlap exactly when the disk says so.
    #[test]
    fn overlap_is_what_the_disk_says_for_any_two_ways_of_writing_a_folder() {
        use proptest::prelude::*;
        let w = World::new("[al]\ntype = alias\nremote = $T/a\n[lo]\ntype = local\n");
        let root = w.dir.path().canonicalize().unwrap();
        let root = root.to_str().unwrap();
        std::fs::create_dir_all(w.dir.path().join("a/b")).unwrap();
        std::fs::create_dir_all(w.dir.path().join("c")).unwrap();
        for (link, to) in [("l1", "a"), ("l2", "a/b"), ("c/l3", "a")] {
            std::os::unix::fs::symlink(format!("{root}/{to}"), w.dir.path().join(link)).unwrap();
        }
        // (as written, the path on disk it stands for before links)
        let bases = [
            ("$T", "$T"),
            ("$T/a", "$T/a"),
            ("$T/l1", "$T/l1"),
            ("$T/l2", "$T/l2"),
            ("$T/c", "$T/c"),
            ("al:", "$T/a"),
            ("al:b", "$T/a/b"),
            ("lo:$T/", "$T"),
            (":local:$T/c", "$T/c"),
        ];
        let written = || {
            let part =
                prop::sample::select(vec!["a", "b", "c", "l3", "l1", "A", "x", ".", "..", ""]);
            (0..bases.len(), prop::collection::vec(part, 0..4))
        };
        let spell = |(base, parts): &(usize, Vec<&str>)| {
            let (text, mut disk) = (bases[*base].0, bases[*base].1.to_string());
            let mut text = text.to_string();
            let account_alone = text.ends_with([':', '/']);
            for (i, p) in parts.iter().enumerate() {
                if i > 0 || !account_alone {
                    text.push('/');
                }
                text.push_str(p);
                disk.push('/');
                disk.push_str(p);
            }
            // rclone cleans the names before it looks at the disk; an alias
            // never goes above its own folder's text.
            let disk = disk.replace("$T", root);
            (text, format!("/{}", clean(&disk).join("/")))
        };
        proptest!(cases(300), |(a in written(), b in written())| {
            let (a_text, a_disk) = spell(&a);
            let (b_text, b_disk) = spell(&b);
            // Stay inside the temporary folder.
            prop_assume!(a_disk.starts_with(root) && b_disk.starts_with(root));
            let real = |disk: &str| {
                std::fs::create_dir_all(disk).unwrap();
                PathBuf::from(std::fs::canonicalize(disk).unwrap().to_str().unwrap().to_lowercase())
            };
            let (x, y) = (real(&a_disk), real(&b_disk));
            let want = x.starts_with(&y) || y.starts_with(&x);
            prop_assert_eq!(w.overlap(&a_text, &b_text), want, "{} = {:?}, {} = {:?}", a_text, x, b_text, y);
        });
    }

    /// Runs on several threads, each taking its folders: no two that conflict
    /// are ever held at once, and every one gets its turn.
    #[test]
    fn no_two_conflicting_runs_ever_hold_their_folders_together() {
        use proptest::prelude::*;
        const FOLDERS: [&str; 5] = ["a", "a/x", "a/y", "b", "c"];
        let run = || {
            let some = || prop::collection::vec(0..FOLDERS.len(), 0..3);
            (some(), some(), 0u64..3)
        };
        proptest!(cases(6), |(runs in prop::collection::vec(run(), 2..5))| {
            let w = World::new("");
            let held: std::sync::Mutex<Vec<usize>> = Default::default();
            let nested = |a: &usize, b: &usize| {
                let (a, b) = (Path::new(FOLDERS[*a]), Path::new(FOLDERS[*b]));
                a.starts_with(b) || b.starts_with(a)
            };
            let any = |a: &[usize], b: &[usize]| a.iter().any(|x| b.iter().any(|y| nested(x, y)));
            let conflict = |i: usize, j: usize| {
                let ((r1, w1, _), (r2, w2, _)) = (&runs[i], &runs[j]);
                any(w1, w2) || any(w1, r2) || any(r1, w2)
            };
            std::thread::scope(|scope| {
                for (i, (reads, writes, ms)) in runs.iter().enumerate() {
                    let (w, held, conflict) = (&w, &held, &conflict);
                    let at = |list: &[usize]| {
                        list.iter().flat_map(|&f| w.at(&format!("$T/{}", FOLDERS[f]))).collect()
                    };
                    let used = Use { reads: at(reads), writes: at(writes) };
                    scope.spawn(move || {
                        let end = std::time::Instant::now() + Duration::from_secs(30);
                        let guard = super::hold(&w.conf, &used, || std::time::Instant::now() > end, || {});
                        let guard = guard.expect("its turn comes").expect("the list is written");
                        {
                            let mut held = held.lock().unwrap();
                            for &other in held.iter() {
                                assert!(!conflict(i, other), "{i} and {other} are held together");
                            }
                            held.push(i);
                        }
                        std::thread::sleep(Duration::from_millis(*ms * 40));
                        held.lock().unwrap().retain(|&x| x != i);
                        drop(guard);
                    });
                }
            });
        });
    }
}
