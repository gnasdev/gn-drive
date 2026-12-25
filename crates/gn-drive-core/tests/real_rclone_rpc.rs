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

// ---- Nothing is deleted that nobody asked for ------------------------------

impl App {
    /// A flow with one connection; returns its last status and error.
    fn run_flow(&self, id: &str, op: Value, confirm: Value) -> (String, String) {
        let mut op = op;
        op["id"] = json!("O");
        self.ok(
            "flows.save",
            json!({"flow": {"id": id, "name": id, "operations": [op]}}),
        );
        self.ok(
            "flows.execute",
            json!({"id": id, "allowEmptySource": confirm}),
        );
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let snap = self.ok("runtime.snapshot", json!({}));
            let flows = snap["flows"].as_array().unwrap();
            let flow = flows.iter().find(|f| f["id"] == id).cloned();
            let flow = flow.unwrap_or_default();
            let status = flow["status"].as_str().unwrap_or("").to_string();
            if ["completed", "failed", "cancelled"].contains(&status.as_str())
                && !self.container.flow_engine.is_running(id)
            {
                let error = flow["ops"][0]["lastError"].as_str().unwrap_or("");
                return (status, error.to_string());
            }
            assert!(Instant::now() < end, "no end of run: {snap}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn remote(&self, name: &str, kind: &str, options: &str) {
        let conf = self.tmp.path().join("config/rclone.conf");
        let mut text = std::fs::read_to_string(&conf).unwrap_or_default();
        text.push_str(&format!("\n[{name}]\ntype = {kind}\n{options}\n"));
        std::fs::write(conf, text).unwrap();
    }
}

#[test]
fn an_empty_source_never_empties_the_target_unless_it_is_confirmed() {
    let Some(app) = app() else { return };
    for (i, action) in ["push", "pull"].into_iter().enumerate() {
        let name = format!("e{i}");
        let (a, b) = app.pair(&name);
        let (from, to) = if action == "push" { (&a, &b) } else { (&b, &a) };
        let kept = tree(to);
        std::fs::remove_dir_all(from).unwrap();
        // Folders without a file in them, as an unmounted volume or a lost
        // download leaves them.
        std::fs::create_dir_all(from.join("empty/inside")).unwrap();
        app.profile(&name, &a, &b, json!({}));
        assert_eq!(app.run(&name, json!({"action": action})), "failed");
        assert_eq!(tree(to), kept, "{action}");
        let allowed = json!({"action": action, "allowEmptySource": true});
        assert_eq!(app.run(&name, allowed), "completed");
        assert_eq!(tree(to), files(&[]), "{action}: confirmed");
    }
}

#[test]
fn a_confirmation_counts_for_one_connection_and_one_run() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("once");
    std::fs::remove_dir_all(&a).unwrap();
    std::fs::create_dir_all(&a).unwrap();
    let op = json!({"sourcePath": a, "targetPath": b, "action": "push"});
    for confirm in [Value::Null, json!([]), json!(["another"])] {
        let (status, error) = app.run_flow("F", op.clone(), confirm);
        assert_eq!(status, "failed");
        assert!(error.contains("source folder is empty"), "{error}");
        assert_eq!(tree(&b), files(TARGET));
    }
    let (status, error) = app.run_flow("F", op.clone(), json!(["O"]));
    assert_eq!((status.as_str(), error.as_str()), ("completed", ""));
    assert_eq!(tree(&b), files(&[]));
    // The next run asks again.
    put(&b, TARGET);
    assert_eq!(app.run_flow("F", op, Value::Null).0, "failed");
    assert_eq!(tree(&b), files(TARGET));
}

#[test]
fn a_confirmed_empty_source_still_obeys_the_delete_limit() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("limit");
    std::fs::remove_dir_all(&a).unwrap();
    std::fs::create_dir_all(&a).unwrap();
    app.profile("limit", &a, &b, json!({"maxDelete": 1}));
    // Within the limit or not, an empty source is asked about first.
    assert_eq!(app.run("limit", json!({})), "failed");
    assert_eq!(tree(&b), files(TARGET));
    assert_eq!(
        app.run("limit", json!({"allowEmptySource": true})),
        "failed"
    );
    assert_eq!(tree(&b).len(), 1);
}

#[test]
fn a_source_whose_files_are_all_filtered_out_counts_as_empty() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("rules");
    // Only the target has a file these rules let through.
    app.profile("rules", &a, &b, json!({"includedPaths": ["*.key"]}));
    assert_eq!(app.run("rules", json!({})), "failed");
    assert_eq!(tree(&b), files(TARGET));
    // And here neither side has one: there is nothing to delete.
    app.profile("rules", &a, &b, json!({"includedPaths": ["*.none"]}));
    assert_eq!(app.run("rules", json!({})), "completed");
    assert_eq!(tree(&b), files(TARGET));
    // Excluded files are the ones to be deleted here.
    let all = json!({"includedPaths": ["*.none"], "deleteExcluded": true});
    app.profile("rules", &a, &b, all);
    assert_eq!(app.run("rules", json!({})), "failed");
    assert_eq!(tree(&b), files(TARGET));
}

#[test]
fn an_empty_source_and_an_empty_target_is_no_reason_to_stop() {
    let Some(app) = app() else { return };
    let (a, b) = (app.tmp.path().join("n/a"), app.tmp.path().join("n/b"));
    std::fs::create_dir_all(&a).unwrap();
    app.profile("new", &a, &b, json!({}));
    assert_eq!(app.run("new", json!({})), "completed");
}

/// rclone compares names, so it does not see any of these.
#[test]
fn a_source_inside_its_target_is_never_deleted() {
    let Some(app) = app() else { return };
    app.remote("disk", "local", "");
    let sub = &[("sub/two.txt", "2"), ("one.txt", "1")];
    let root = app.tmp.path().join("nest");
    let link = app.tmp.path().join("link");
    std::os::unix::fs::symlink(root.join("sub"), &link).unwrap();
    let up = app.tmp.path().join("up");
    std::os::unix::fs::symlink(&root, &up).unwrap();
    let path = |p: &Path| p.to_string_lossy().into_owned();
    for (from, to) in [
        (path(&link), path(&root)),
        (path(&link) + "/", path(&root) + "/"),
        (path(&root.join("sub")), path(&up)),
        (path(&root), path(&link)),
        (format!("disk:{}/sub", path(&root)), path(&root)),
        (path(&root.join("sub")), path(&root)),
        (path(&root.join("SUB")), path(&root)),
    ] {
        for action in ["push", "pull", "bi", "bi-resync"] {
            put(&root, sub);
            let (a, b) = (PathBuf::from(&from), PathBuf::from(&to));
            app.profile("nest", &a, &b, json!({}));
            let state = app.run("nest", json!({"action": action, "allowEmptySource": true}));
            assert_eq!(state, "failed", "{action} {from} -> {to}");
            assert_eq!(tree(&root), files(sub), "{action} {from} -> {to}");
        }
    }
}

#[test]
fn a_folder_that_depends_on_where_the_app_was_started_is_refused() {
    let Some(app) = app() else { return };
    app.remote("disk", "local", "");
    app.remote("all", "alias", "remote = /");
    let (a, _) = app.pair("rel");
    // Each names the disk, or the working folder: "/" for an app opened from
    // the Finder. All of them as the side that is only read here.
    for odd in [
        "~/x",
        ".",
        "..",
        "docs",
        "disk:",
        "disk:x",
        "disk:/",
        "all:",
        "/Volumes/..",
        "/System/Volumes/Data",
    ] {
        app.profile("rel", Path::new(odd), &a, json!({"dryRun": true}));
        let err = app
            .d
            .handle("sync.profile", json!({"profile": "rel", "wait": true}));
        let err = err.unwrap_err();
        assert_eq!(tree(&a), files(SOURCE), "{odd}");
        let said = ["whole path", "whole disk"];
        assert!(said.iter().any(|s| err.message.contains(s)), "{odd}: {err}");
    }
}

#[test]
fn a_schedule_with_an_unknown_action_runs_nothing() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("sched");
    app.profile("sched", &a, &b, json!({}));
    assert!(
        app.container
            .sync_engine
            .start_sync("mirror", "sched")
            .is_err()
    );
    assert_eq!((tree(&a), tree(&b)), (files(SOURCE), files(TARGET)));
}

/// The delete limit is a number of files, but rclone takes a percentage for a
/// two-way run: 200 was an error, and 60 allowed more than no limit at all.
#[test]
fn a_delete_limit_never_loosens_a_two_way_run() {
    let Some(app) = app() else { return };
    for limit in [3, 60, 95, 200] {
        let name = format!("two{limit}");
        let root = app.tmp.path().join(&name);
        let (a, b) = (root.join("a"), root.join("b"));
        for i in 0..10 {
            put(&a, &[(&format!("{i}.txt"), "x")]);
        }
        std::fs::create_dir_all(&b).unwrap();
        app.profile(&name, &a, &b, json!({"maxDelete": limit}));
        assert_eq!(app.run(&name, json!({"action": "bi-resync"})), "completed");
        for i in 0..9 {
            std::fs::remove_file(a.join(format!("{i}.txt"))).unwrap();
        }
        let _ = app.run(&name, json!({"action": "bi"}));
        assert_eq!(tree(&b).len(), 10, "limit {limit}");
    }
}

/// The window offers a filter file. It was saved and never used, so a file it
/// protects was deleted from the target.
#[test]
fn the_rules_of_a_filter_file_hold() {
    let Some(app) = app() else { return };
    let (a, b) = app.pair("filter");
    let rules = app.tmp.path().join("rules.txt");
    std::fs::write(&rules, "- keep/**\n").unwrap();
    app.profile("filter", &a, &b, json!({"filterFromFile": rules}));
    assert_eq!(app.run("filter", json!({})), "completed");
    let mut want = files(SOURCE);
    want.insert("keep/secret.key".into(), "key".into());
    assert_eq!(tree(&b), want);
    // A rules file that is gone stops the run.
    std::fs::remove_file(&rules).unwrap();
    put(&b, TARGET);
    let before = tree(&b);
    assert_eq!(app.run("filter", json!({})), "failed");
    assert_eq!(tree(&b), before);
}
