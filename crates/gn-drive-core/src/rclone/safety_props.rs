//! Random trees left by an interrupted push, run through the real client and a
//! real rclone on local folders (an `alias` remote, so the target counts as a
//! remote). The rule of formal/PairRuns.tla, on real files: while the push is
//! on record, nothing replaces or deletes the complete copy.
//!
//! Needs `rclone` on PATH. `GN_DRIVE_PROPTEST_CASES` sets the number of cases.

use super::client::RcloneClient;
use super::recovery::{self, Marker, Window};
use super::types::{ProfileFlags, RcloneAction, SyncConfig};
use crate::logger::Logger;
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Names that filter rules could read as patterns.
const NAMES: [&str; 12] = [
    "a.bin",
    "b c.txt",
    "x[1].bin",
    "x1.bin",
    "{y}.bin",
    "s*?.bin",
    "tail ",
    "tiếng.txt",
    "sub/f.bin",
    "sub/[g] {h}.txt",
    "-dash.bin",
    "# hash.txt",
];

#[derive(Debug, Clone)]
enum State {
    /// Both sides complete.
    Same,
    /// The push was cut off: the target holds this many bytes of the source.
    Cut(usize),
    NotSent,
    RemoteOnly,
}

#[derive(Debug, Clone)]
struct File {
    state: State,
    content: Vec<u8>,
}

fn file() -> impl Strategy<Value = File> {
    proptest::collection::vec(any::<u8>(), 2..40)
        .prop_flat_map(|content| {
            let state = prop_oneof![
                Just(State::Same),
                (0..content.len()).prop_map(State::Cut),
                Just(State::NotSent),
                Just(State::RemoteOnly),
            ];
            (state, Just(content))
        })
        .prop_map(|(state, content)| File { state, content })
}

fn tree() -> impl Strategy<Value = BTreeMap<usize, File>> {
    proptest::collection::btree_map(0..NAMES.len(), file(), 1..7)
}

/// A profile's own name rules, which run behind the ones that hold files back.
fn rules() -> impl Strategy<Value = ProfileFlags> {
    let list = |v: &'static str| prop_oneof![Just(Vec::new()), Just(vec![v.to_string()])];
    (list("*.bin"), list("*.txt"), any::<bool>()).prop_map(
        |(includes, excludes, delete_excluded)| ProfileFlags {
            includes,
            excludes,
            delete_excluded,
            ..ProfileFlags::default()
        },
    )
}

struct Pair {
    _dir: tempfile::TempDir,
    local: PathBuf,
    remote: PathBuf,
    client: RcloneClient,
    conf: String,
}

fn write(root: &Path, name: &str, content: &[u8], old: bool) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    if old {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(at).unwrap();
    }
}

impl Pair {
    /// The two sides as a push from `local` to `r:` left them, on record.
    fn after_a_broken_push(tree: &BTreeMap<usize, File>) -> Pair {
        let dir = tempfile::tempdir().unwrap();
        let (local, remote) = (dir.path().join("local"), dir.path().join("remote"));
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&remote).unwrap();
        let conf = dir.path().join("rclone.conf");
        let section = format!("[r]\ntype = alias\nremote = {}\n", remote.display());
        fs::write(&conf, section).unwrap();
        let conf = conf.to_str().unwrap().to_string();
        for (i, f) in tree {
            let name = NAMES[*i];
            if !matches!(f.state, State::RemoteOnly) {
                write(&local, name, &f.content, true);
            }
            match f.state {
                State::Same | State::RemoteOnly => write(&remote, name, &f.content, true),
                State::Cut(n) => write(&remote, name, &f.content[..n], false),
                State::NotSent => {}
            }
        }
        let client = RcloneClient::new(None, &conf, &Logger::quiet())
            .expect("these tests need rclone on PATH");
        let pair = Pair {
            _dir: dir,
            local,
            remote,
            client,
            conf,
        };
        let now = recovery::unix_now();
        pair.marker()
            .set(Window {
                since: now - 60,
                until: Some(now + 5),
            })
            .unwrap();
        pair
    }

    fn marker(&self) -> Marker {
        Marker::new(&self.conf, "one-way", self.local.to_str().unwrap(), "r:")
    }

    fn run(&self, action: RcloneAction, profile: ProfileFlags) {
        let local = self.local.to_str().unwrap().to_string();
        let remote = "r:".to_string();
        // Push and pull are both given as (local, remote); a re-sync lets
        // path 1, the remote, win.
        let (source, dest) = match action {
            RcloneAction::BiResync => (remote, local),
            _ => (local, remote),
        };
        let cfg = SyncConfig {
            action,
            source,
            dest,
            profile: Some(profile),
            // Some trees have files on the target only.
            allow_empty_source: true,
            ..SyncConfig::default()
        };
        if let Err(e) = self.client.sync(&cfg, None, None) {
            panic!("{action:?} failed: {}\n{}", e.message, e.result.stderr);
        }
    }
}

fn cases() -> ProptestConfig {
    let cases = std::env::var("GN_DRIVE_PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16);
    ProptestConfig {
        cases,
        max_shrink_iters: 200,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(cases())]

    /// The other direction neither shortens nor deletes a local file.
    #[test]
    fn a_pull_after_a_broken_push_harms_no_local_file(tree in tree(), profile in rules()) {
        let pair = Pair::after_a_broken_push(&tree);
        pair.run(RcloneAction::Pull, profile);
        for (i, f) in &tree {
            if !matches!(f.state, State::RemoteOnly) {
                let have = fs::read(pair.local.join(NAMES[*i])).ok();
                prop_assert_eq!(have.as_deref(), Some(&f.content[..]), "{:?}", NAMES[*i]);
            }
        }
        prop_assert!(pair.marker().is_set(), "the push is still unfinished");
    }

    /// Running the push again completes every cut file, then drops the record.
    #[test]
    fn the_next_push_completes_every_cut_file(tree in tree()) {
        let pair = Pair::after_a_broken_push(&tree);
        pair.run(RcloneAction::Push, ProfileFlags::default());
        for (i, f) in &tree {
            let name = NAMES[*i];
            let there = fs::read(pair.remote.join(name)).ok();
            if matches!(f.state, State::RemoteOnly) {
                prop_assert_eq!(there, None, "a push mirrors: {:?}", name);
            } else {
                prop_assert_eq!(there.as_deref(), Some(&f.content[..]), "{:?}", name);
                let here = fs::read(pair.local.join(name)).ok();
                prop_assert_eq!(here.as_deref(), Some(&f.content[..]), "{:?}", name);
            }
        }
        prop_assert!(!pair.marker().is_set());
    }

    /// A re-sync that lets the pushed-to side win repairs it first.
    #[test]
    fn a_resync_after_a_broken_push_keeps_every_complete_file(tree in tree()) {
        let pair = Pair::after_a_broken_push(&tree);
        pair.run(RcloneAction::BiResync, ProfileFlags::default());
        for (i, f) in &tree {
            let name = NAMES[*i];
            for side in [&pair.local, &pair.remote] {
                let have = fs::read(side.join(name)).ok();
                prop_assert_eq!(have.as_deref(), Some(&f.content[..]), "{:?}", name);
            }
        }
    }
}
