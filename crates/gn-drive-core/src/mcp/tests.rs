//! Temp config dir, fake rclone, memory keychain: nothing real is touched.

use super::tools::{APP_ACTIONS, CLI_COMMANDS, EXCLUDED_METHODS, TOOLS};
use super::*;
use crate::keychain::MemorySecureStore;
use crate::rclone::testing::{FakeRunner, Response};
use std::collections::HashSet;

struct Fx {
    _dir: tempfile::TempDir,
    dir: String,
    fake: Arc<FakeRunner>,
    server: Arc<McpServer>,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_string_lossy().into_owned();
    let fake = Arc::new(FakeRunner::new());
    let server = McpServer::new(McpOptions {
        config_dir: path.clone(),
        version: "1.0.0".into(),
        key_store: Some(Arc::new(MemorySecureStore::new())),
        rclone_runner: Some(fake.clone()),
        logger: Some(Logger::quiet()),
        ..McpOptions::default()
    });
    Fx {
        _dir: dir,
        dir: path,
        fake,
        server,
    }
}

impl Fx {
    /// `(isError, body)` of a `tools/call`.
    fn call(&self, name: &str, arguments: Value) -> (bool, Value) {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let reply = self.server.handle_line(&line.to_string()).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            result["isError"].as_bool().unwrap(),
            serde_json::from_str(text).unwrap(),
        )
    }

    fn ok(&self, name: &str, arguments: Value) -> Value {
        let (is_error, body) = self.call(name, arguments);
        assert!(!is_error, "{name}: {body}");
        body
    }

    fn code(&self, name: &str, arguments: Value) -> String {
        let (is_error, body) = self.call(name, arguments);
        assert!(is_error, "{name} should fail: {body}");
        body["error"]["code"].as_str().unwrap().to_string()
    }

    fn lock_is_free(&self) -> bool {
        InstanceLocker::acquire(&self.dir).is_ok()
    }
}

fn profile() -> Value {
    json!({"profile": {"name": "p", "from": "/tmp/gnd-mcp-a", "to": "/tmp/gnd-mcp-b", "direction": "push"}})
}

#[test]
fn every_dispatcher_method_is_a_tool_or_excluded_with_a_reason() {
    let methods: HashSet<&str> = Dispatcher::methods().collect();
    let mapped: Vec<&str> = TOOLS.iter().filter_map(|t| t.method).collect();
    let excluded: Vec<&str> = EXCLUDED_METHODS.iter().map(|(m, _)| *m).collect();
    let mut covered = HashSet::new();
    for method in mapped.iter().chain(&excluded) {
        assert!(
            methods.contains(method),
            "{method} is not a dispatcher method"
        );
        assert!(covered.insert(*method), "{method} is listed twice");
    }
    let missing: Vec<_> = methods.difference(&covered).collect();
    assert!(
        missing.is_empty(),
        "add a tool or an exclusion for {missing:?}"
    );
    let names: HashSet<&str> = TOOLS.iter().map(|t| t.name).collect();
    assert_eq!(names.len(), TOOLS.len(), "tool names are unique");
}

#[test]
fn cli_and_app_tables_name_real_tools() {
    let targets = CLI_COMMANDS
        .iter()
        .map(|(_, to)| *to)
        .chain(APP_ACTIONS.iter().map(|(_, _, to)| *to));
    for to in targets {
        if to.starts_with("excluded:") || to.starts_with("window:") {
            continue;
        }
        let list = to.split(';').next().unwrap();
        for name in list.split_whitespace() {
            assert!(tools::find(name).is_some(), "no tool {name} ({to})");
        }
    }
}

#[test]
fn every_app_use_case_is_mapped() {
    let doc = include_str!("../../../../docs/gpui/use-cases.md");
    let ids: Vec<u32> = doc
        .lines()
        .filter_map(|l| l.strip_prefix("- [")?.split_once("UC-"))
        .filter_map(|(_, rest)| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()
        })
        .collect();
    assert!(ids.len() > 200, "use cases found: {}", ids.len());
    let missing: Vec<u32> = ids
        .into_iter()
        .filter(|id| !APP_ACTIONS.iter().any(|(a, b, _)| a <= id && id <= b))
        .collect();
    assert!(missing.is_empty(), "map in APP_ACTIONS: UC {missing:?}");
}

#[test]
fn protocol_handshake_list_and_errors() {
    let f = fx();
    let ask = |line: &str| -> Value {
        serde_json::from_str(&f.server.handle_line(line).unwrap()).unwrap()
    };
    let init = ask(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "gn-drive");
    assert!(
        f.server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none()
    );
    let list = ask(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let listed = list["result"]["tools"].as_array().unwrap();
    assert_eq!(listed.len(), TOOLS.len());
    for (tool, entry) in TOOLS.iter().zip(listed) {
        let destructive = tool.risk == Risk::Destructive;
        assert_eq!(entry["annotations"]["destructiveHint"], destructive);
        assert_eq!(
            entry["inputSchema"]["properties"].get("confirm").is_some(),
            destructive,
            "{}",
            tool.name
        );
    }
    assert_eq!(ask("nonsense")["error"]["code"], -32700);
    assert_eq!(
        ask(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#)["error"]["code"],
        -32601
    );
    assert_eq!(
        ask(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope"}}"#)["error"]
            ["code"],
        -32602
    );
}

#[test]
fn serve_answers_each_line_and_frees_the_lock() {
    #[derive(Clone, Default)]
    struct Out(Arc<Mutex<Vec<u8>>>);
    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let f = fx();
    let input = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n\
        {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"profiles_list\"}}\n";
    let out = Out::default();
    f.server.serve(input.as_bytes(), out.clone()).unwrap();
    let text = String::from_utf8(out.0.lock().clone()).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(f.lock_is_free());
}

#[test]
fn destructive_tools_need_confirm_and_change_nothing_without_it() {
    let f = fx();
    for tool in TOOLS.iter().filter(|t| t.risk == Risk::Destructive) {
        assert_eq!(f.code(tool.name, json!({})), "confirmation_required");
    }
    assert_eq!(f.code("profiles_save", profile()), "confirmation_required");
    assert_eq!(f.ok("profiles_list", json!({}))["profiles"], json!([]));
    assert!(f.fake.calls().is_empty(), "{:?}", f.fake.calls());
}

#[test]
fn profile_and_flow_round_trip_and_the_lock_is_released() {
    let f = fx();
    let mut save = profile();
    save["confirm"] = json!(true);
    f.ok("profiles_save", save);
    assert_eq!(
        f.ok("profiles_get", json!({"name": "p"}))["profile"]["from"],
        "/tmp/gnd-mcp-a"
    );
    let flow = f.ok("flows_create", json!({"name": "f"}));
    let id = flow["flow"]["id"].as_str().unwrap().to_string();
    let added = f.ok(
        "operations_create",
        json!({"flowID": id, "confirm": true, "operation": {"sourcePath": "/tmp/gnd-mcp-a", "targetPath": "/tmp/gnd-mcp-b"}}),
    );
    assert!(added.to_string().contains("gnd-mcp-b"));
    f.ok("flows_delete", json!({"id": id, "confirm": true}));
    assert_eq!(f.ok("flows_list", json!({}))["flows"], json!([]));
    assert!(f.lock_is_free());
}

#[test]
fn a_busy_config_dir_allows_reads_only() {
    let f = fx();
    let owner = InstanceLocker::acquire(&f.dir).unwrap();
    f.ok("profiles_list", json!({}));
    f.ok("doctor", json!({}));
    assert_eq!(
        f.code("flows_create", json!({"name": "x"})),
        "instance_busy"
    );
    assert_eq!(f.code("runtime_snapshot", json!({})), "instance_busy");
    drop(owner);
    f.ok("flows_create", json!({"name": "x"}));
}

#[test]
fn credentials_are_refused_on_the_way_in_and_masked_on_the_way_out() {
    let f = fx();
    let refused = json!({"name": "s", "type": "sftp", "config": {"host": "h", "pass": "hunter2"}});
    assert_eq!(f.code("remotes_add", refused), "secret_refused");
    assert!(f.fake.calls().is_empty());

    assert_eq!(
        f.code("flows_create", json!({"name": "password=***"})),
        "invalid_params"
    );
    assert_eq!(
        f.code(
            "service_install",
            json!({"confirm": true, "execPath": "/bin/sh"})
        ),
        "invalid_params"
    );

    f.fake.on(
        &["lsd"],
        Response::new()
            .stderr("failed: token=sekret123 password: hunter2")
            .exit(1),
    );
    f.fake.on(&["listremotes"], Response::new().stdout("s:"));
    let (is_error, body) = f.call("remotes_test", json!({"name": "s"}));
    assert!(is_error);
    let text = body.to_string();
    assert!(
        !text.contains("sekret123") && !text.contains("hunter2"),
        "{text}"
    );

    std::fs::write(
        Path::new(&f.dir).join("gn-drive.err.log"),
        "x password=hunter2\n",
    )
    .unwrap();
    let log = f.ok("logs_read", json!({"source": "service"}));
    assert_eq!(log["err"][0], "x password=***");
}

#[test]
fn a_run_keeps_the_engine_until_it_ends() {
    let f = fx();
    let mut save = profile();
    save["confirm"] = json!(true);
    f.ok("profiles_save", save);
    // Dry runs need no confirm.
    let done = f.ok(
        "sync_profile",
        json!({"profile": "p", "dryRun": true, "wait": true}),
    );
    assert_eq!(done["state"], "completed");
    let history = f.ok("history_list", json!({}));
    assert_eq!(
        history["entries"].as_array().map(Vec::len),
        Some(1),
        "{history}"
    );
}

#[test]
fn a_saved_schedule_does_not_fire_here() {
    let f = fx();
    let flow = f.ok("flows_create", json!({"name": "f"}))["flow"].clone();
    let mut saved = flow.clone();
    saved["scheduleEnabled"] = json!(true);
    saved["scheduleCron"] = json!("* * * * * *");
    saved["operations"] =
        json!([{"id": "o", "sourcePath": "/tmp/gnd-mcp-a", "targetPath": "/tmp/gnd-mcp-b"}]);
    f.ok("flows_save", json!({"flow": saved, "confirm": true}));
    let tasks = f.ok("runtime_tasks", json!({}));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(tasks, f.ok("runtime_tasks", json!({})));
    assert!(f.fake.calls().is_empty(), "{:?}", f.fake.calls());
}

fn saved_flow(f: &Fx) -> String {
    let mut flow = f.ok("flows_create", json!({"name": "f"}))["flow"].clone();
    flow["operations"] = json!([{"id": "o", "sourceRemote": "s", "sourcePath": "a", "targetPath": "/tmp/gnd-mcp-b", "action": "push"}]);
    let id = flow["id"].as_str().unwrap().to_string();
    f.ok("flows_save", json!({"flow": flow, "confirm": true}));
    id
}

#[test]
fn a_flow_started_in_the_background_stays_open_until_stopped() {
    let f = fx();
    f.fake.on(&["lsf"], Response::new().stdout("file"));
    f.fake.on(&["copy"], Response::new().hang_until_cancelled());
    f.fake.on(&["sync"], Response::new().hang_until_cancelled());
    let id = saved_flow(&f);
    assert_eq!(
        f.ok("flows_execute", json!({"id": id, "confirm": true}))["status"],
        "running"
    );
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        !f.lock_is_free(),
        "the run keeps the engine: {:?}",
        f.fake.calls()
    );
    assert!(
        f.ok("runtime_snapshot", json!({}))
            .to_string()
            .contains(&id)
    );
    f.ok("flows_stop", json!({"id": id}));
    for _ in 0..100 {
        f.server.close_if_idle();
        if f.lock_is_free() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the engine stayed open after the stop");
}

#[test]
fn a_sign_in_keeps_the_engine_and_the_link_is_intact() {
    use crate::rpc::oauth::testing::{FakeSpawner, Script, URL_OUTPUT};
    let mut f = fx();
    let spawner = FakeSpawner::new();
    spawner.push_script(Script {
        initial: vec![(crate::rclone::StreamKind::Stderr, URL_OUTPUT.into())],
        ..Script::default()
    });
    let mut options = f.server.options.clone();
    let fake_spawner = spawner.clone();
    options.configure = Some(Arc::new(move |d: &Dispatcher| {
        d.set_oauth_spawner(Arc::new(fake_spawner.clone()))
    }));
    f.server = McpServer::new(options);
    let started = f.ok(
        "remotes_oauth_start",
        json!({"type": "drive", "confirm": true}),
    );
    let link = started["authURL"].as_str().unwrap();
    assert!(URL_OUTPUT.contains(link), "{link}");
    assert!(!f.lock_is_free());
    f.ok(
        "remotes_oauth_cancel",
        json!({"sessionID": started["sessionID"]}),
    );
    assert!(f.lock_is_free());
}

#[test]
fn the_document_names_every_tool_and_exclusion() {
    let doc = include_str!("../../../../docs/mcp.md");
    for tool in TOOLS {
        assert!(doc.contains(&format!("`{}`", tool.name)), "{}", tool.name);
    }
    for (method, _) in EXCLUDED_METHODS {
        assert!(doc.contains(&format!("`{method}`")), "{method}");
    }
}

#[test]
fn service_tools_leave_the_lock_to_the_service() {
    let mut f = fx();
    let mut options = f.server.options.clone();
    let dir = f.dir.clone();
    let free = Arc::new(Mutex::new(Vec::new()));
    let seen = free.clone();
    options.configure = Some(Arc::new(move |_: &Dispatcher| {
        seen.lock().push(InstanceLocker::acquire(&dir).is_ok())
    }));
    f.server = McpServer::new(options);
    f.ok("service_health", json!({}));
    f.ok("history_list", json!({}));
    assert_eq!(*free.lock(), [true, false]);
}
