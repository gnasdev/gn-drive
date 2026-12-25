//! What a run does to real files: the dispatcher drives the installed rclone
//! over two folders in a temp dir. Only local paths, a temp config dir and an
//! in-memory key store. Skips when rclone is not on PATH.
#![cfg(feature = "test-util")]

use gn_drive_core::container::{AppContainer, ContainerOptions};
use gn_drive_core::keychain::MemorySecureStore;
use gn_drive_core::logger::Logger;
use gn_drive_core::rpc::{Dispatcher, Options};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn rclone() -> Option<String> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("rclone"))
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

struct App {
    tmp: tempfile::TempDir,
    container: Arc<AppContainer>,
    d: Arc<Dispatcher>,
}

impl Drop for App {
    fn drop(&mut self) {
        self.d.shutdown();
        self.container.close();
    }
}

/// `None` when there is no rclone to run.
fn app() -> Option<App> {
    let Some(bin) = rclone() else {
        eprintln!("skipping: rclone not on PATH");
        return None;
    };
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let container = AppContainer::new(ContainerOptions {
        config_dir: config.to_string_lossy().into_owned(),
        portal_mode: true,
        version: "test".into(),
        key_store: Some(Arc::new(MemorySecureStore::new())),
        rclone_binary: bin,
        logger: Some(Logger::quiet()),
        ..Default::default()
    })
    .expect("container");
    container.sync_engine.start();
    let d = Dispatcher::start(
        container.clone(),
        "",
        Options {
            exit_on_shutdown: false,
            log_buffer_capacity: 100,
            ..Default::default()
        },
    );
    Some(App { tmp, container, d })
}

/// Relative path → contents, for every file below `root`.
fn tree(root: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.map(Result::unwrap) {
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                out.insert(
                    p.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                    std::fs::read_to_string(&p).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

fn put(root: &Path, contents: &[(&str, &str)]) {
    for (name, text) in contents {
        let p = root.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

const SOURCE: &[(&str, &str)] = &[("new.txt", "from source"), ("sub/deep.txt", "deep")];
const TARGET: &[(&str, &str)] = &[("only-target.txt", "keep me"), ("keep/secret.key", "key")];

impl App {
    fn wait_for_history(&self, n: usize) {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let h = self.ok("history.list", json!({"limit": 100}));
            if h["entries"].as_array().unwrap().len() >= n {
                return;
            }
            assert!(Instant::now() < end, "no end of run: {h}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn ok(&self, method: &str, params: Value) -> Value {
        self.d
            .handle(method, params)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// A fresh source and target pair.
    fn pair(&self, name: &str) -> (PathBuf, PathBuf) {
        let a = self.tmp.path().join(name).join("a");
        let b = self.tmp.path().join(name).join("b");
        put(&a, SOURCE);
        put(&b, TARGET);
        (a, b)
    }

    fn profile(&self, name: &str, a: &Path, b: &Path, extra: Value) {
        let mut p = json!({"name": name, "from": a, "to": b, "direction": "push"});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        self.ok("profiles.save", json!({"profile": p}));
    }

    /// Run a profile to its end; returns the state recorded in history.
    fn run(&self, name: &str, extra: Value) -> String {
        let mut p = json!({"profile": name, "wait": true});
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        // A failed run is an error of the call; history says so too.
        let _ = self.d.handle("sync.profile", p);
        let h = self.ok("history.list", json!({"limit": 100}));
        h["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["profileName"] == name)
            .unwrap_or_else(|| panic!("no history for {name}: {h}"))["state"]
            .as_str()
            .unwrap()
            .to_string()
    }
}

#[test]
fn a_preview_changes_neither_folder_for_any_action() {
    let Some(app) = app() else { return };
    for (i, action) in ["push", "pull", "bi", "bi-resync"].into_iter().enumerate() {
        let name = format!("p{i}");
        let (a, b) = app.pair(&name);
        app.profile(&name, &a, &b, json!({}));
        app.run(&name, json!({"action": action, "dryRun": true}));
        assert_eq!(tree(&a), files(SOURCE), "{action}: source changed");
        assert_eq!(tree(&b), files(TARGET), "{action}: target changed");
    }
}

#[test]
fn the_dry_run_action_and_a_dry_run_profile_change_nothing() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("action");
    app.profile("action", &a, &b, json!({}));
    assert_eq!(app.run("action", json!({"action": "dry-run"})), "completed");
    assert_eq!((tree(&a), tree(&b)), (files(SOURCE), files(TARGET)));

    let (a, b) = app.pair("saved");
    app.profile("saved", &a, &b, json!({"dryRun": true}));
    assert_eq!(app.run("saved", json!({})), "completed");
    assert_eq!((tree(&a), tree(&b)), (files(SOURCE), files(TARGET)));
}

#[test]
fn push_and_pull_replace_the_right_side_and_leave_the_other() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("push");
    app.profile("push", &a, &b, json!({}));
    assert_eq!(app.run("push", json!({})), "completed");
    assert_eq!(tree(&a), files(SOURCE));
    assert_eq!(tree(&b), files(SOURCE));

    let (a, b) = app.pair("pull");
    app.profile("pull", &a, &b, json!({}));
    assert_eq!(app.run("pull", json!({"action": "pull"})), "completed");
    assert_eq!(tree(&a), files(TARGET));
    assert_eq!(tree(&b), files(TARGET));
}

#[test]
fn an_excluded_file_on_the_target_is_not_deleted() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("ex");
    app.profile("ex", &a, &b, json!({"excludedPaths": ["keep/**"]}));
    assert_eq!(app.run("ex", json!({})), "completed");
    let mut want = files(SOURCE);
    want.insert("keep/secret.key".into(), "key".into());
    assert_eq!(tree(&b), want);
}

#[test]
fn a_delete_limit_stops_the_run_before_it_deletes_more() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("max");
    app.profile("max", &a, &b, json!({"maxDelete": 1}));
    assert_eq!(app.run("max", json!({})), "failed");
    // Two files are only on the target; one of them must still be there.
    let left = tree(&b);
    assert!(
        TARGET.iter().any(|(name, _)| left.contains_key(*name)),
        "{left:?}"
    );
}

#[test]
fn a_flow_step_that_is_a_preview_changes_nothing() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("flow");
    for (i, action) in ["push", "pull", "bi", "bi-resync"].into_iter().enumerate() {
        let id = format!("F{i}");
        app.ok(
            "flows.save",
            json!({"flow": {"id": id, "name": id, "operations": [{
                "id": format!("O{i}"), "sourcePath": a, "targetPath": b,
                "action": action, "syncConfig": {"dryRun": true},
            }]}}),
        );
        app.ok("flows.execute", json!({"id": id}));
        app.wait_for_history(i + 1);
        assert_eq!(tree(&a), files(SOURCE), "{action}: source changed");
        assert_eq!(tree(&b), files(TARGET), "{action}: target changed");
    }
}

#[test]
fn a_missing_source_folder_never_empties_the_target() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("gone");
    std::fs::remove_dir_all(&a).unwrap();
    app.profile("gone", &a, &b, json!({}));
    assert_eq!(app.run("gone", json!({})), "failed");
    assert_eq!(tree(&b), files(TARGET));
}

#[test]
fn an_action_that_is_not_offered_is_refused_before_anything_runs() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("odd");
    app.profile("odd", &a, &b, json!({}));
    for action in ["move", "copy", "sync", "Push", "delete"] {
        let err = app
            .d
            .handle(
                "sync.profile",
                json!({"profile": "odd", "action": action, "wait": true}),
            )
            .unwrap_err();
        assert_eq!(err.code, "invalid_action", "{action}");
    }
    assert_eq!((tree(&a), tree(&b)), (files(SOURCE), files(TARGET)));
}
