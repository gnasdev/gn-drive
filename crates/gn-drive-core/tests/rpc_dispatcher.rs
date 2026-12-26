//! Port of the dispatcher half of `Tests/GNDriveCoreTests/RPCTests.swift`:
//! round-trips per method group, locked gating, validation errors. Runs
//! against a container built with `FakeRunner` / `MemorySecureStore` / a temp
//! dir (no real rclone, no network, no keychain).
#![cfg(feature = "test-util")]

use gn_drive_core::container::{AppContainer, ContainerOptions};
use gn_drive_core::event_bus::{BusEvent, topic};
use gn_drive_core::keychain::MemorySecureStore;
use gn_drive_core::logger::Logger;
use gn_drive_core::rclone::testing::{FakeRunner, Response};
use gn_drive_core::rpc::{Dispatcher, LogBuffer, Options, RpcError};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Fixture {
    _dir: tempfile::TempDir,
    dir: String,
    runner: Arc<FakeRunner>,
    container: Arc<AppContainer>,
    d: Arc<Dispatcher>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.d.shutdown();
        self.container.close();
    }
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_string_lossy().into_owned();
    let runner = Arc::new(FakeRunner::new());
    runner.on(&["version"], Response::new().stdout("rclone v1.99.0-test"));
    let opts = ContainerOptions {
        config_dir: dir.clone(),
        portal_mode: true,
        version: "test".into(),
        key_store: Some(Arc::new(MemorySecureStore::new())),
        rclone_runner: Some(runner.clone()),
        logger: Some(Logger::quiet()),
        ..Default::default()
    };
    let container = AppContainer::new(opts).expect("container");
    container.sync_engine.start();
    let o = Options {
        exit_on_shutdown: false,
        log_buffer_capacity: 100,
        ..Default::default()
    };
    let d = Dispatcher::start(container.clone(), "", o);
    Fixture {
        _dir: tmp,
        dir,
        runner,
        container,
        d,
    }
}

impl Fixture {
    fn ok(&self, method: &str, params: Value) -> Value {
        self.d
            .handle(method, params)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }
    fn err(&self, method: &str, params: Value) -> RpcError {
        match self.d.handle(method, params) {
            Ok(v) => panic!("{method} unexpectedly succeeded: {v}"),
            Err(e) => e,
        }
    }
    fn code(&self, method: &str, params: Value) -> String {
        self.err(method, params).code
    }
}

fn poll<T>(timeout_ms: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

// MARK: - System

#[test]
fn ping_snapshot_doctor_and_settings() {
    let f = fixture();
    let ping = f.ok("ping", json!({}));
    assert_eq!(ping["pong"], true);
    assert_eq!(ping["protocol"], 1);
    assert_eq!(ping["version"], "test");

    let snap = f.ok("state.snapshot", json!({"sections": ["auth", "settings"]}));
    assert_eq!(snap["locked"], false);
    assert!(snap.get("auth").is_some());
    assert!(snap.get("appSettings").is_some());
    assert!(snap.get("flows").is_none());

    let doctor = f.ok("doctor", json!({"includeDataFiles": true}));
    assert!(doctor.get("ok").is_some());
    assert!(!doctor["checks"].as_array().unwrap().is_empty());
    assert!(doctor.get("dataFiles").is_some());

    let set = f.ok("settings.set", json!({"settings": {"debugMode": true}}));
    assert_eq!(set["settings"]["debugMode"], true);
    assert_eq!(
        f.ok("settings.get", json!({}))["settings"]["debugMode"],
        true
    );

    let logs = f.ok("logs.read", json!({"limit": 5}));
    assert!(logs.get("lines").is_some());

    let health = f.ok("service.health", json!({}));
    assert_eq!(health["present"], false);

    let status = f.ok("service.status", json!({"scope": "user"}));
    assert_eq!(status["scope"], "user");
    assert!(status.get("plistPath").is_some());
}

#[test]
fn state_snapshot_full_when_unlocked() {
    let f = fixture();
    let snap = f.ok("state.snapshot", json!({}));
    for k in [
        "flows",
        "remotes",
        "profiles",
        "history",
        "runtime",
        "appSettings",
        "paths",
    ] {
        assert!(snap.get(k).is_some(), "missing {k}");
    }
    assert_eq!(snap["rcloneVersion"], "rclone v1.99.0-test");
    let rev = &snap["runtime"]["revision"];
    assert!(rev.is_i64() || rev.is_u64());
    assert_eq!(
        f.code("state.snapshot", json!({"sections": "auth"})),
        "invalid_params"
    );
    // Unknown sections are ignored.
    let s = f.ok("state.snapshot", json!({"sections": ["bogus"]}));
    assert!(s.get("flows").is_none() && s.get("appSettings").is_none());
}

#[test]
fn unknown_method_and_invalid_params() {
    let f = fixture();
    assert_eq!(f.code("nope", json!({})), "unknown_method");
    assert_eq!(f.err("nope", json!({})).message, "unknown method: nope");
    assert_eq!(f.code("flows.get", json!({})), "invalid_params");
    assert_eq!(f.code("ping", json!([1])), "invalid_params");
    assert_eq!(f.code("logs.read", json!({"limit": -1})), "invalid_params");
    assert_eq!(
        f.code("logs.read", json!({"level": "loud"})),
        "invalid_params"
    );
    assert_eq!(f.ok("app.quit", Value::Null)["quitting"], true);
    // null params are accepted
    assert_eq!(f.ok("ping", Value::Null)["pong"], true);
}

#[test]
fn logs_read_sees_logger_sink() {
    let f = fixture();
    f.container.log.info("rpc test log line", &[("k", "v")]);
    let v = f.ok("logs.read", json!({"level": "info"}));
    let lines = v["lines"].as_array().unwrap();
    let hit = lines
        .iter()
        .find(|l| l["msg"] == "rpc test log line")
        .expect("line present");
    assert_eq!(hit["level"], "INFO");
    assert_eq!(hit["fields"]["k"], "v");
}

#[test]
fn hello_data_shape() {
    let f = fixture();
    let h = f.d.hello_data("/tmp/x.lock", 42);
    assert_eq!(h["protocol"], 1);
    assert_eq!(h["pid"], 42);
    assert_eq!(h["engine"], "GNDriveCore");
    assert_eq!(h["setup"], false);
    assert_eq!(h["passwordRequired"], false);
    assert_eq!(h["instance"]["lockPath"], "/tmp/x.lock");
    assert_eq!(h["paths"]["configDir"], f.dir.as_str());
    assert!(
        h["paths"]["dbPath"]
            .as_str()
            .unwrap()
            .ends_with("gn-drive.db")
    );
    assert_eq!(h["capabilities"]["doctor"], true);
}

// MARK: - Auth gating

#[test]
fn auth_lifecycle_and_locked_gate() {
    let f = fixture();
    let setup = f.ok("auth.setup", json!({"password": "testpass"}));
    assert_eq!(setup["setup"], true);
    assert_eq!(setup["unlocked"], true);

    f.ok("auth.lock", json!({}));
    assert!(f.d.is_locked());
    assert_eq!(f.code("flows.list", json!({})), "locked");
    assert_eq!(f.code("runtime.snapshot", json!({})), "locked");
    assert_eq!(f.err("flows.list", json!({})).data.unwrap()["setup"], true);

    // Always-available methods still work while locked.
    assert_eq!(f.ok("ping", json!({}))["pong"], true);
    let snap = f.ok("state.snapshot", json!({}));
    assert!(snap.get("auth").is_some());
    assert_eq!(snap["locked"], true);
    assert_eq!(snap["flows"], json!([]));
    assert_eq!(snap["runtime"]["revision"], 0);

    assert_eq!(
        f.code("auth.unlock", json!({"password": "wrong"})),
        "invalid_password"
    );
    let e = f.err("auth.unlock", json!({"password": "wrong"}));
    assert!(e.data.unwrap()["failedAttempts"].as_i64().unwrap() >= 1);
    let unlocked = f.ok("auth.unlock", json!({"password": "testpass"}));
    assert_eq!(unlocked["unlocked"], true);

    f.ok(
        "auth.changePassword",
        json!({"oldPassword": "testpass", "newPassword": "newpass"}),
    );
    f.ok("auth.lock", json!({}));
    assert_eq!(
        f.code("auth.unlock", json!({"password": "testpass"})),
        "invalid_password"
    );
    f.ok("auth.unlock", json!({"password": "newpass"}));

    let removed = f.ok("auth.removePassword", json!({"password": "newpass"}));
    assert_eq!(removed["setup"], false);
    assert!(!f.d.is_locked());
}

#[test]
fn password_change_keeps_what_was_written_before_and_after() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    f.ok("flows.create", json!({"id": "before", "name": "before"}));
    assert_eq!(
        f.code(
            "auth.changePassword",
            json!({"oldPassword": "wrong", "newPassword": "newpass"})
        ),
        "invalid_password"
    );
    f.ok(
        "auth.changePassword",
        json!({"oldPassword": "testpass", "newPassword": "newpass"}),
    );
    f.ok("flows.create", json!({"id": "after", "name": "after"}));
    f.ok("auth.lock", json!({}));
    f.ok("auth.unlock", json!({"password": "newpass"}));
    let flows = f.ok("flows.list", json!({}));
    let mut ids: Vec<&str> = flows["flows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["after", "before"]);
}

#[test]
fn a_wrong_password_on_remove_keeps_the_data_open() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    f.ok("flows.create", json!({"id": "a", "name": "a"}));
    assert_eq!(
        f.code("auth.removePassword", json!({"password": "wrong"})),
        "invalid_password"
    );
    assert_eq!(
        f.ok("flows.list", json!({}))["flows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_running_sync_is_not_marked_as_cut_off_by_a_password_change() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    let gate = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let open = gate.clone();
    f.runner.on(&["sync"], Response::new().stderr("line"));
    f.runner.set_line_hook(move |_, _, _| {
        let end = Instant::now() + Duration::from_secs(10);
        while !open.load(std::sync::atomic::Ordering::SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    f.container
        .sync_engine
        .start_path_sync("push", "p", "/tmp/a", "/tmp/b", None, false)
        .unwrap();
    let state = || {
        let rows = f.container.store()?.list_history(1, 0).ok()?;
        rows.first().map(|h| h.state.clone())
    };
    poll(1000, || state().filter(|s| s == "running")).expect("running row");
    f.ok(
        "auth.changePassword",
        json!({"oldPassword": "testpass", "newPassword": "newpass"}),
    );
    assert_eq!(state().unwrap(), "running");
    assert_eq!(f.code("auth.lock", json!({})), "sync_running");
    assert_eq!(state().unwrap(), "running");
    gate.store(true, std::sync::atomic::Ordering::SeqCst);
    poll(4000, || state().filter(|s| s == "completed")).expect("completed row");
    poll(4000, || f.d.handle("auth.lock", json!({})).ok()).expect("lock afterwards");
}

#[test]
fn a_refused_lock_keeps_the_data_open() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    f.ok("flows.create", json!({"id": "a", "name": "a"}));
    let db = std::path::Path::new(&f.dir).join("gn-drive.db");
    let other = rusqlite::Connection::open(&db).unwrap();
    other
        .query_row("SELECT count(*) FROM flows", [], |_| Ok(()))
        .unwrap();
    assert_eq!(f.code("auth.lock", json!({})), "database_in_use");
    assert!(!f.d.is_locked());
    f.ok("flows.list", json!({}));
    drop(other);
    f.ok("auth.lock", json!({}));
    assert!(f.d.is_locked());
}

#[test]
fn an_empty_rclone_conf_does_not_lock_the_user_out() {
    let f = fixture();
    let conf = std::path::Path::new(&f.dir).join("rclone.conf");
    let enc = std::path::Path::new(&f.dir).join("rclone.conf.enc");
    f.ok("auth.setup", json!({"password": "testpass"}));
    std::fs::write(&conf, "").unwrap();
    f.ok("auth.lock", json!({}));
    assert!(!enc.exists() && !conf.exists());
    f.ok("auth.unlock", json!({"password": "testpass"}));
}

#[test]
fn auth_setup_validation_and_events() {
    let f = fixture();
    assert_eq!(f.code("auth.setup", json!({})), "invalid_params");
    assert_eq!(
        f.code("auth.setup", json!({"password": "ab"})),
        "password_too_short"
    );
    let sub = f
        .container
        .bus
        .subscribe(&[topic::AUTH_UNLOCKED, topic::AUTH_LOCKED]);
    f.ok("auth.setup", json!({"password": "testpass"}));
    assert_eq!(
        f.code("auth.setup", json!({"password": "testpass"})),
        "already_setup"
    );
    assert!(matches!(
        sub.recv_timeout(Duration::from_secs(2)),
        Some(BusEvent::AuthUnlocked(_))
    ));
    f.ok("auth.lock", json!({}));
    assert!(matches!(
        sub.recv_timeout(Duration::from_secs(2)),
        Some(BusEvent::AuthLocked(_))
    ));
}

// MARK: - Flows and operations

fn op(id: &str, dir: &str, action: &str) -> Value {
    json!({"id": id, "sourceRemote": "", "sourcePath": dir, "targetRemote": "", "targetPath": dir, "action": action})
}

#[test]
fn flow_and_operation_round_trip() {
    let f = fixture();
    let dir = f.dir.clone();
    let sub = f.container.bus.subscribe(&[topic::STATE_CHANGED]);

    let created = f.ok("flows.create", json!({"name": "Nightly", "id": "F1"}));
    assert_eq!(created["flow"]["id"], "F1");
    match sub.recv_timeout(Duration::from_secs(2)) {
        Some(BusEvent::StateChanged(e)) => {
            assert_eq!((e.domain.as_str(), e.id.as_str()), ("flows", "F1"));
        }
        other => panic!("expected state:changed, got {other:?}"),
    }
    assert_eq!(f.code("flows.create", json!({"id": "F1"})), "flow_exists");

    let op1 = f.ok(
        "operations.create",
        json!({"flowID": "F1", "operation": op("O1", &dir, "push")}),
    );
    assert_eq!(op1["operation"]["id"], "O1");
    let op2 = f.ok(
        "operations.create",
        json!({"flowId": "F1", "operation": op("O2", &dir, "pull")}),
    );
    assert_eq!(op2["operation"]["sortOrder"], 1);
    // legacy "pull" normalizes to push
    assert_eq!(op2["operation"]["action"], "push");

    let updated = f.ok(
        "operations.update",
        json!({"flowID": "F1", "operationID": "O1", "patch": {"action": "bi"}}),
    );
    assert_eq!(updated["operation"]["action"], "bi");
    assert_eq!(
        f.code(
            "operations.update",
            json!({"flowID": "F1", "operationID": "zz", "patch": {}})
        ),
        "operation_not_found"
    );
    assert_eq!(
        f.code(
            "operations.update",
            json!({"flowID": "F1", "operationID": "O1"})
        ),
        "invalid_params"
    );

    let reordered = f.ok(
        "operations.reorder",
        json!({"flowID": "F1", "operationIDs": ["O2", "O1"]}),
    );
    let ids: Vec<&str> = reordered["flow"]["operations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["O2", "O1"]);
    assert_eq!(
        f.code(
            "operations.reorder",
            json!({"flowID": "F1", "operationIDs": ["O1"]})
        ),
        "invalid_params"
    );
    assert_eq!(
        f.code(
            "operations.reorder",
            json!({"flowID": "F1", "operationIDs": ["O1", "O1"]})
        ),
        "invalid_params"
    );

    f.ok(
        "operations.delete",
        json!({"flowID": "F1", "operationID": "O2"}),
    );
    assert_eq!(
        f.code(
            "operations.delete",
            json!({"flowID": "F1", "operationID": "O2"})
        ),
        "operation_not_found"
    );
    assert_eq!(
        f.code(
            "operations.create",
            json!({"flowID": "nope", "operation": {}})
        ),
        "flow_not_found"
    );

    let got = f.ok("flows.get", json!({"id": "F1"}));
    assert_eq!(got["flow"]["name"], "Nightly");
    assert_eq!(got["flow"]["operations"].as_array().unwrap().len(), 1);
    assert_eq!(f.code("flows.get", json!({"id": "nope"})), "flow_not_found");
    assert_eq!(
        f.ok("flows.list", json!({}))["flows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let save = f.ok(
        "flows.save",
        json!({"flow": {
            "id": "F1", "name": "Nightly v2", "scheduleEnabled": true, "scheduleCron": "not a cron",
            "operations": [op("O1", &dir, "push")],
        }}),
    );
    assert_eq!(save["warnings"][0]["code"], "invalid_cron");
    assert_eq!(save["flow"]["name"], "Nightly v2");
    assert_eq!(
        f.code("flows.save", json!({"flow": {"name": "x"}})),
        "invalid_params"
    );
    assert_eq!(
        f.err("flows.save", json!({"flow": {"name": "x"}}))
            .data
            .unwrap()["field"],
        "flow.id"
    );
    assert_eq!(f.code("flows.save", json!({})), "invalid_params");

    let deleted = f.ok("flows.delete", json!({"id": "F1"}));
    assert_eq!(deleted["deleted"], true);
    assert_eq!(f.code("flows.get", json!({"id": "F1"})), "flow_not_found");
    assert_eq!(
        f.code("flows.delete", json!({"id": "F1"})),
        "flow_not_found"
    );
}

#[test]
fn flow_create_defaults_and_canvas() {
    let f = fixture();
    let c = f.ok("flows.create", json!({"canvas": {"zoom": 2}}));
    assert_eq!(c["flow"]["name"], "Untitled flow");
    assert_eq!(c["flow"]["canvas"]["zoom"], 2);
    assert!(!c["flow"]["id"].as_str().unwrap().is_empty());
}

#[test]
fn flows_execute_stop_errors() {
    let f = fixture();
    assert_eq!(f.code("flows.stop", json!({"id": "none"})), "not_running");
    f.ok("flows.create", json!({"id": "E1", "name": "empty"}));
    assert_eq!(f.code("flows.execute", json!({"id": "E1"})), "flow_empty");
    assert_eq!(f.code("flows.execute", json!({})), "invalid_params");
}

#[test]
fn a_running_flow_cannot_be_changed_or_deleted() {
    let f = fixture();
    f.runner
        .on(&["sync"], Response::new().hang_until_cancelled());
    let op = json!({"id": "O1", "sourcePath": "/tmp/a", "targetPath": "/tmp/b", "action": "push"});
    f.ok(
        "flows.save",
        json!({"flow": {"id": "R", "name": "run", "operations": [op]}}),
    );
    let before = f.ok("flows.get", json!({"id": "R"}));
    f.ok("flows.execute", json!({"id": "R"}));
    for (method, params) in [
        ("flows.save", json!({"flow": {"id": "R", "name": "other"}})),
        ("flows.delete", json!({"id": "R"})),
        ("operations.create", json!({"flowID": "R", "operation": {}})),
        (
            "operations.update",
            json!({"flowID": "R", "operationID": "O1", "patch": {"targetPath": "/"}}),
        ),
        (
            "operations.delete",
            json!({"flowID": "R", "operationID": "O1"}),
        ),
        (
            "operations.reorder",
            json!({"flowID": "R", "operationIDs": ["O1"]}),
        ),
    ] {
        assert_eq!(f.code(method, params), "flow_busy", "{method}");
    }
    assert_eq!(f.ok("flows.get", json!({"id": "R"})), before);
    f.ok("flows.stop", json!({"id": "R"}));
    poll(5000, || f.d.handle("flows.delete", json!({"id": "R"})).ok())
        .expect("delete after the run stopped");
}

// MARK: - Profiles, schedules, sync

/// Listed by hand on purpose: a method that slips out of the lock gate, or an
/// auth change that leaves data open, has to fail here.
#[test]
fn while_locked_no_method_reads_or_changes_data() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    f.ok("auth.lock", json!({}));
    let before = f.runner.calls().len();
    for method in [
        "flows.list",
        "flows.get",
        "flows.create",
        "flows.save",
        "flows.delete",
        "flows.execute",
        "flows.stop",
        "operations.create",
        "operations.update",
        "operations.delete",
        "operations.reorder",
        "runtime.snapshot",
        "runtime.tasks",
        "remotes.list",
        "remotes.add",
        "remotes.test",
        "remotes.delete",
        "remotes.oauth.start",
        "remotes.oauth.complete",
        "remotes.oauth.cancel",
        "fs.list",
        "profiles.list",
        "profiles.get",
        "profiles.save",
        "profiles.delete",
        "schedules.list",
        "sync.profile",
        "sync.stop",
        "boards.list",
        "boards.get",
        "boards.save",
        "boards.delete",
        "boards.execute",
        "boards.stop",
        "boards.status",
        "history.list",
        "history.stats",
        "history.clear",
    ] {
        let params = json!({"name": "x", "id": "x", "profile": "x", "path": "/", "taskID": "x"});
        assert_eq!(f.code(method, params), "locked", "{method}");
    }
    assert_eq!(f.runner.calls().len(), before, "rclone ran while locked");

    // A wrong password opens nothing.
    f.err("auth.unlock", json!({"password": "not-it"}));
    assert_eq!(f.code("history.list", json!({})), "locked");
}

#[test]
fn a_saved_profile_keeps_every_optional_setting() {
    let f = fixture();
    let limits = json!({
        "maxDelete": 5, "maxDepth": 3, "multiThreadStreams": 2,
        "retries": 4, "lowLevelRetries": 6, "tpsLimit": 2.5,
    });
    let mut profile = json!({"name": "limits", "from": "/a", "to": "/b", "direction": "push"});
    for (k, v) in limits.as_object().unwrap() {
        profile[k] = v.clone();
    }
    f.ok("profiles.save", json!({"profile": profile}));
    let got = f.ok("profiles.get", json!({"name": "limits"}));
    for (k, v) in limits.as_object().unwrap() {
        assert_eq!(got["profile"][k], *v, "{k}");
    }
}

#[test]
fn profile_and_sync_round_trip() {
    let f = fixture();
    let (src, dst) = (format!("{}/src", f.dir), format!("{}/dst", f.dir));
    std::fs::create_dir_all(&src).unwrap();

    let saved = f.ok(
        "profiles.save",
        json!({"profile": {"name": "local", "from": src, "to": dst, "direction": "push", "parallel": 2, "bogusKey": 1}}),
    );
    assert_eq!(saved["profile"]["name"], "local");
    assert_eq!(saved["profile"]["parallel"], 2);
    assert!(saved["profile"].get("bogusKey").is_none());

    let got = f.ok("profiles.get", json!({"name": "local"}));
    assert_eq!(got["profile"]["direction"], "push");
    assert_eq!(
        f.code("profiles.get", json!({"name": "x"})),
        "profile_not_found"
    );
    assert_eq!(
        f.code("profiles.save", json!({"profile": {"name": ""}})),
        "missing_name"
    );
    assert_eq!(
        f.code(
            "profiles.save",
            json!({"profile": {"name": "p", "direction": "weird"}})
        ),
        "invalid_direction"
    );
    assert_eq!(
        f.code(
            "profiles.save",
            json!({"profile": {"name": "p", "parallel": "many"}})
        ),
        "invalid_params"
    );
    assert_eq!(f.code("profiles.save", json!({})), "invalid_params");

    assert_eq!(
        f.ok("profiles.list", json!({}))["profiles"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(f.ok("schedules.list", json!({})).get("schedules").is_some());

    let sync = f.ok("sync.profile", json!({"profile": "local", "wait": true}));
    assert_eq!(sync["state"], "completed");
    assert_eq!(sync["action"], "push");
    assert!(!sync["taskID"].as_str().unwrap().is_empty());
    assert!(!f.runner.calls().is_empty());

    assert!(f.ok("runtime.tasks", json!({})).get("tasks").is_some());

    let entries = poll(3000, || {
        let e = f.ok("history.list", json!({"limit": 10}))["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        (!e.is_empty()).then_some(e)
    })
    .expect("history entry recorded");
    assert_eq!(entries[0]["profileName"], "local");
    let stats = f.ok("history.stats", json!({}));
    assert!(stats["totalSyncs"].as_i64().unwrap() >= 1);
    assert_eq!(
        f.ok("history.list", json!({"profile": "other"}))["entries"],
        json!([])
    );
    assert_eq!(
        f.ok("history.list", json!({"profile": "local"}))["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(f.ok("history.list", json!({}))["total"], Value::Null);
    assert_eq!(f.ok("history.clear", json!({}))["cleared"], true);
    assert!(
        f.ok("history.list", json!({}))["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    assert_eq!(
        f.code("sync.stop", json!({"taskID": "none"})),
        "task_not_found"
    );
    assert_eq!(
        f.code("sync.profile", json!({"profile": "local", "action": "wat"})),
        "invalid_action"
    );
    assert_eq!(
        f.code("sync.profile", json!({"profile": "ghost"})),
        "profile_not_found"
    );

    let deleted = f.ok("profiles.delete", json!({"name": "local"}));
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        f.code("profiles.delete", json!({"name": "local"})),
        "profile_not_found"
    );
}

#[test]
fn history_validation() {
    let f = fixture();
    assert_eq!(
        f.code("history.list", json!({"limit": -1})),
        "invalid_params"
    );
    assert_eq!(
        f.code("history.list", json!({"offset": -1})),
        "invalid_params"
    );
    assert_eq!(
        f.code("history.list", json!({"limit": "x"})),
        "invalid_params"
    );
    assert_eq!(
        f.ok("history.list", json!({"limit": 5000}))["entries"],
        json!([])
    );
}

#[test]
fn sync_profile_dry_run_returns_running_state_without_wait() {
    let f = fixture();
    f.ok(
        "profiles.save",
        json!({"profile": {"name": "p", "from": format!("{}/i", f.dir), "to": format!("{}/o", f.dir)}}),
    );
    let r = f.ok(
        "sync.profile",
        json!({"profile": "p", "dryRun": true, "wait": true}),
    );
    assert_eq!(r["state"], "completed");
    assert!(
        f.runner
            .calls()
            .iter()
            .any(|c| c.iter().any(|a| a == "--dry-run"))
    );
}

// MARK: - Remotes and filesystem (scripted rclone only)

#[test]
fn remotes_providers_list_and_errors() {
    let f = fixture();
    f.runner.on(
        &["config", "providers"],
        Response::new().stdout(
            r#"[{"Name":"local","Description":"Local Disk","Prefix":"local","Options":[]}]"#,
        ),
    );
    f.runner
        .on(&["listremotes"], Response::new().stdout("scratch:"));
    let providers = f.ok("remotes.providers", json!({}));
    assert_eq!(providers["providers"][0]["name"], "local");
    assert_eq!(providers["cached"], false);
    assert_eq!(f.ok("remotes.providers", json!({}))["cached"], true);
    assert_eq!(
        f.ok("remotes.providers", json!({"refresh": true}))["cached"],
        false
    );

    let listed = f.ok("remotes.list", json!({}));
    assert!(
        listed["remotes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "scratch")
    );

    assert_eq!(
        f.code("remotes.test", json!({"name": "nope"})),
        "remote_not_found"
    );
    assert_eq!(
        f.code("remotes.delete", json!({"name": "nope"})),
        "remote_not_found"
    );
    assert_eq!(
        f.code("fs.list", json!({"path": "relative"})),
        "fs_missing_path"
    );
    assert_eq!(f.code("remotes.test", json!({})), "invalid_params");
}

// MARK: - Boards

#[test]
fn board_crud_and_errors() {
    let f = fixture();
    let dir = f.dir.clone();
    let saved = f.ok(
        "boards.save",
        json!({"board": {
            "id": "B1", "name": "Legacy",
            "nodes": [{"id": "n1", "remoteName": "", "path": dir, "label": "one", "x": 1.5}],
            "edges": [{"id": "e1", "sourceID": "n1", "targetID": "n1", "action": "push"},
                      {"sourceId": "n1", "targetId": "n1", "action": "push", "syncConfig": {"a": 1}}],
        }}),
    );
    assert_eq!(saved["board"]["id"], "B1");
    assert_eq!(saved["board"]["edges"].as_array().unwrap().len(), 2);
    assert!(
        saved["board"]["edges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| !e["id"].as_str().unwrap().is_empty())
    );

    let got = f.ok("boards.get", json!({"id": "B1"}));
    assert_eq!(got["board"]["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(got["board"]["nodes"][0]["x"], 1.5);

    let list = f.ok("boards.list", json!({}));
    assert!(
        list["boards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["id"] == "B1")
    );
    assert!(list["boards"][0].get("nodes").is_none());

    let empty = f.ok(
        "boards.save",
        json!({"board": {"id": "B2", "name": "Empty", "nodes": [], "edges": []}}),
    );
    assert_eq!(empty["board"]["id"], "B2");
    assert_eq!(f.code("boards.execute", json!({"id": "B2"})), "board_empty");
    assert_eq!(
        f.code("boards.execute", json!({"id": "nope"})),
        "board_not_found"
    );
    assert_eq!(
        f.code("boards.stop", json!({"id": "B2"})),
        "board_not_running"
    );
    assert_eq!(
        f.ok("boards.status", json!({"id": "B2"}))["run"],
        Value::Null
    );

    assert_eq!(
        f.code("boards.save", json!({"board": {"id": " ", "name": "x"}})),
        "invalid_params"
    );
    assert_eq!(
        f.code("boards.save", json!({"board": {"id": "B3", "name": ""}})),
        "invalid_params"
    );
    let e = f.err(
        "boards.save",
        json!({"board": {"id": "B3", "name": "x", "nodes": [{"label": "l"}]}}),
    );
    assert_eq!(e.data.unwrap()["field"], "board.nodes[0].id");
    assert_eq!(
        f.code(
            "boards.save",
            json!({"board": {"id": "B3", "name": "x", "nodes": [1]}})
        ),
        "invalid_params"
    );

    f.ok("boards.delete", json!({"id": "B2"}));
    assert_eq!(f.code("boards.get", json!({"id": "B2"})), "board_not_found");
    assert_eq!(
        f.code("boards.delete", json!({"id": "B2"})),
        "board_not_found"
    );
}

// MARK: - Settings

#[test]
fn settings_set_validation() {
    let f = fixture();
    assert_eq!(f.code("settings.set", json!({})), "invalid_params");
    let e = f.err("settings.set", json!({"settings": {"debugMode": "maybe"}}));
    assert_eq!(e.data.unwrap()["field"], "settings.debugMode");
    let ok = f.ok(
        "settings.set",
        json!({"settings": {"minimizeToTray": "yes", "startAtLogin": null}}),
    );
    assert_eq!(ok["settings"]["minimizeToTray"], true);
    assert_eq!(ok["settings"]["startAtLogin"], false);
}

// MARK: - Push events

#[test]
fn dispatcher_subscribe_receives_state_changed() {
    let f = fixture();
    let rx = f.d.subscribe();
    f.ok("flows.create", json!({"id": "S1"}));
    let ev = poll(3000, || {
        rx.try_recv().ok().filter(|e| e.name == "state:changed")
    })
    .expect("state:changed pushed");
    assert_eq!(ev.data["domain"], "flows");
    assert_eq!(ev.data["id"], "S1");
    assert!(ev.to_frame().starts_with("{\"event\":\"state:changed\""));
}

#[test]
fn dispatcher_new_with_explicit_parts() {
    let f = fixture();
    let buf = Arc::new(LogBuffer::new(10));
    let bridge = gn_drive_core::rpc::bridge::EventBridge::new(
        f.container.clone(),
        buf.clone(),
        &Options::default(),
    );
    let d = Dispatcher::new(f.container.clone(), buf, "", bridge);
    assert_eq!(d.handle("ping", json!({})).unwrap()["pong"], true);
    d.shutdown();
}

// MARK: - Lock while a run is going

#[test]
fn lock_is_refused_while_a_sync_runs() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    f.ok("flows.create", json!({"id": "F1"}));
    f.ok(
        "operations.create",
        json!({"flowID": "F1", "operation": {"id": "O1", "sourceRemote": "",
               "sourcePath": format!("{}/i", f.dir), "targetRemote": "",
               "targetPath": format!("{}/o", f.dir), "action": "push"}}),
    );
    f.runner
        .on(&["sync"], Response::new().hang_until_cancelled());
    f.ok("flows.execute", json!({"id": "F1"}));
    poll(5000, || {
        (!f.runner.calls_for("sync").is_empty()).then_some(())
    })
    .expect("run started");

    let error = f.err("auth.lock", json!({}));
    assert_eq!(error.code, "sync_running", "{}", error.message);
    assert!(error.message.contains("Stop it"), "{}", error.message);
    assert_eq!(f.ok("auth.status", json!({}))["unlocked"], true);

    f.ok("flows.stop", json!({"id": "F1"}));
    let locked = poll(5000, || f.d.handle("auth.lock", json!({})).ok()).expect("lock after stop");
    assert_eq!(locked["unlocked"], false);
    // The stopped run was saved before the database closed.
    f.ok("auth.unlock", json!({"password": "testpass"}));
    let history = f.ok("history.list", json!({}));
    assert_eq!(history["entries"][0]["state"], "cancelled");
}

#[test]
fn a_failed_unlock_is_locked_again() {
    let f = fixture();
    f.ok("auth.setup", json!({"password": "testpass"}));
    f.ok("auth.lock", json!({}));
    f.d.shutdown();
    f.container.close();

    // The same folder, opened by a build whose rclone cannot be found.
    let container = AppContainer::new(ContainerOptions {
        config_dir: f.dir.clone(),
        portal_mode: true,
        rclone_binary: format!("{}/no-rclone", f.dir),
        logger: Some(Logger::quiet()),
        ..Default::default()
    })
    .expect("container");
    let d = Dispatcher::start(
        container.clone(),
        "",
        Options {
            exit_on_shutdown: false,
            ..Default::default()
        },
    );
    d.handle("auth.unlock", json!({"password": "testpass"}))
        .expect_err("unlock");
    let status = d.handle("auth.status", json!({})).unwrap();
    assert_eq!(status["unlocked"], false);
    assert_eq!(status["plaintextLeft"], false);
    assert!(!std::path::Path::new(&f.dir).join("gn-drive.db").exists());
    d.shutdown();
    container.close();
}

// MARK: - Bad input and refusals, per method

fn flow_on(f: &Fixture, id: &str) {
    f.ok(
        "flows.save",
        json!({"flow": {"id": id, "name": "n", "operations": [
            {"id": "a", "sourcePath": "/tmp/a", "targetPath": "/tmp/b", "action": "push"},
            {"id": "b", "sourcePath": "/tmp/c", "targetPath": "/tmp/d", "action": "push"},
        ]}}),
    );
}

#[test]
fn every_method_refuses_bad_input_with_its_own_code_and_changes_nothing() {
    let f = fixture();
    flow_on(&f, "F");
    let before = f.ok("flows.get", json!({"id": "F"}));
    let cases: &[(&str, Value, &str)] = &[
        ("flows.get", json!({}), "invalid_params"),
        ("flows.get", json!({"id": "nope"}), "flow_not_found"),
        ("flows.get", json!({"id": 7}), "invalid_params"),
        ("flows.create", json!({"name": 7}), "invalid_params"),
        ("flows.create", json!({"id": "F"}), "flow_exists"),
        ("flows.save", json!({}), "invalid_params"),
        ("flows.save", json!({"flow": "x"}), "invalid_params"),
        (
            "flows.save",
            json!({"flow": {"id": "F", "operations": [1]}}),
            "invalid_params",
        ),
        ("flows.delete", json!({}), "invalid_params"),
        ("flows.delete", json!({"id": "nope"}), "flow_not_found"),
        ("flows.execute", json!({}), "invalid_params"),
        ("flows.execute", json!({"id": "nope"}), "not_found"),
        (
            "flows.execute",
            json!({"id": "F", "allowEmptySource": [1]}),
            "invalid_params",
        ),
        ("flows.stop", json!({"id": "F"}), "not_running"),
        (
            "operations.create",
            json!({"flowID": "F"}),
            "invalid_params",
        ),
        (
            "operations.create",
            json!({"flowID": "nope", "operation": {}}),
            "flow_not_found",
        ),
        (
            "operations.update",
            json!({"flowID": "F", "operationID": "a"}),
            "invalid_params",
        ),
        (
            "operations.update",
            json!({"flowID": "F", "operationID": "zz", "patch": {}}),
            "operation_not_found",
        ),
        (
            "operations.delete",
            json!({"flowID": "F"}),
            "invalid_params",
        ),
        (
            "operations.delete",
            json!({"flowID": "F", "operationID": "zz"}),
            "operation_not_found",
        ),
        (
            "operations.reorder",
            json!({"flowID": "F"}),
            "invalid_params",
        ),
        (
            "operations.reorder",
            json!({"flowID": "F", "operationIDs": ["a"]}),
            "invalid_params",
        ),
        (
            "operations.reorder",
            json!({"flowID": "F", "operationIDs": ["a", "a"]}),
            "invalid_params",
        ),
        (
            "operations.reorder",
            json!({"flowID": "F", "operationIDs": ["a", "zz"]}),
            "invalid_params",
        ),
        ("profiles.get", json!({}), "invalid_params"),
        ("profiles.get", json!({"name": "nope"}), "profile_not_found"),
        ("profiles.save", json!({}), "invalid_params"),
        (
            "profiles.delete",
            json!({"name": "nope"}),
            "profile_not_found",
        ),
        ("sync.profile", json!({}), "invalid_params"),
        (
            "sync.profile",
            json!({"profile": "nope"}),
            "profile_not_found",
        ),
        ("sync.stop", json!({}), "invalid_params"),
        ("sync.stop", json!({"taskID": "nope"}), "task_not_found"),
        ("boards.get", json!({"id": "nope"}), "board_not_found"),
        ("boards.save", json!({}), "invalid_params"),
        (
            "boards.save",
            json!({"board": {"name": "n"}}),
            "invalid_params",
        ),
        (
            "boards.save",
            json!({"board": {"id": "b", "name": " "}}),
            "invalid_params",
        ),
        (
            "boards.save",
            json!({"board": {"id": "b", "name": "n", "nodes": [{}]}}),
            "invalid_params",
        ),
        (
            "boards.save",
            json!({"board": {"id": "b", "name": "n", "nodes": [1]}}),
            "invalid_params",
        ),
        (
            "boards.save",
            json!({"board": {"id": "b", "name": "n", "edges": [1]}}),
            "invalid_params",
        ),
        ("boards.delete", json!({"id": "nope"}), "board_not_found"),
        ("boards.execute", json!({"id": "nope"}), "board_not_found"),
        ("boards.stop", json!({"id": "nope"}), "board_not_found"),
        ("boards.status", json!({"id": "nope"}), "board_not_found"),
        ("history.list", json!({"limit": -1}), "invalid_params"),
        ("history.list", json!({"offset": -1}), "invalid_params"),
        ("history.list", json!({"limit": "many"}), "invalid_params"),
        ("settings.set", json!({}), "invalid_params"),
        (
            "settings.set",
            json!({"settings": {"debugMode": "x"}}),
            "invalid_params",
        ),
        ("logs.read", json!({"since": "x"}), "invalid_params"),
        ("doctor", json!({"includeDataFiles": "x"}), "invalid_params"),
        ("auth.setup", json!({}), "invalid_params"),
        ("auth.unlock", json!({}), "invalid_params"),
        (
            "auth.changePassword",
            json!({"oldPassword": "x"}),
            "invalid_params",
        ),
        ("auth.removePassword", json!({}), "invalid_params"),
        ("remotes.add", json!({"name": "a"}), "invalid_params"),
        ("remotes.test", json!({}), "invalid_params"),
        ("remotes.delete", json!({}), "invalid_params"),
        ("remotes.oauth.start", json!({}), "invalid_params"),
        ("remotes.oauth.complete", json!({}), "invalid_params"),
        ("remotes.oauth.cancel", json!({}), "invalid_params"),
        ("fs.list", json!({}), "invalid_params"),
        (
            "fs.list",
            json!({"path": "/", "limit": -1}),
            "invalid_params",
        ),
        ("flows.list", json!([1]), "invalid_params"),
        ("flows.rename", json!({}), "unknown_method"),
    ];
    let mut wrong = Vec::new();
    for (method, params, code) in cases {
        match f.d.handle(method, params.clone()) {
            Ok(v) => wrong.push(format!("{method} {params}: accepted {v}")),
            Err(e) if e.code != *code => {
                wrong.push(format!("{method} {params}: {} {}", e.code, e.message))
            }
            Err(_) => {}
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert_eq!(f.ok("flows.get", json!({"id": "F"})), before);
    assert_eq!(f.ok("boards.list", json!({}))["boards"], json!([]));
    assert_eq!(f.ok("profiles.list", json!({}))["profiles"], json!([]));
}

#[test]
fn operations_are_created_patched_reordered_and_deleted() {
    let f = fixture();
    flow_on(&f, "F");
    let ids = |v: &Value| -> Vec<String> {
        v["flow"]["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["id"].as_str().unwrap().to_string())
            .collect()
    };
    let added = f.ok(
        "operations.create",
        json!({"flowID": "F", "operation": {"sourcePath": "/tmp/e", "action": "pull",
            "syncConfig": {"dryRun": true}}}),
    );
    let new = ids(&added)[2].clone();
    assert!(!new.is_empty());
    let patched = f.ok(
        "operations.update",
        json!({"flowID": "F", "operationID": "a",
            "patch": {"targetPath": "/tmp/z", "id": "hijack", "flowID": "G", "sortOrder": 9}}),
    );
    let first = &patched["flow"]["operations"][0];
    assert_eq!(first["id"], "a", "the id and place are not patched");
    assert_eq!(first["sourcePath"], "/tmp/a", "what is not named is kept");
    assert_eq!(first["targetPath"], "/tmp/z");
    let moved = f.ok(
        "operations.reorder",
        json!({"flowID": "F", "operationIDs": [new, "b", "a"]}),
    );
    assert_eq!(ids(&moved), [new.as_str(), "b", "a"]);
    let left = f.ok(
        "operations.delete",
        json!({"flowID": "F", "operationID": "b"}),
    );
    assert_eq!(ids(&left), [new.as_str(), "a"]);
}

#[test]
fn a_board_is_saved_run_and_stopped_over_rpc() {
    let f = fixture();
    let src = std::path::Path::new(&f.dir).join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a"), "a").unwrap();
    let dst = std::path::Path::new(&f.dir).join("dst");
    f.ok(
        "boards.save",
        json!({"board": {"id": "B", "name": "n",
            "nodes": [{"id": "1", "path": src}, {"id": "2", "path": dst}],
            "edges": [{"sourceID": "1", "targetID": "2", "action": "push"}]}}),
    );
    let got = f.ok("boards.get", json!({"id": "B"}));
    assert!(!got["board"]["edges"][0]["id"].as_str().unwrap().is_empty());
    assert_eq!(
        f.ok("boards.status", json!({"id": "B"}))["run"],
        Value::Null
    );
    assert_eq!(
        f.code("boards.stop", json!({"id": "B"})),
        "board_not_running"
    );
    f.runner
        .on_contains(&["sync"], Response::new().hang_until_cancelled());
    let started = f.ok("boards.execute", json!({"id": "B"}));
    assert_eq!(started["status"], "running");
    assert_eq!(f.code("boards.execute", json!({"id": "B"})), "board_busy");
    f.ok("boards.stop", json!({"id": "B"}));
    poll(10_000, || {
        let run = f.ok("boards.status", json!({"id": "B"}));
        (run["run"]["status"] == "cancelled").then_some(())
    })
    .unwrap_or_else(|| panic!("{}", f.ok("boards.status", json!({"id": "B"}))));
}
