//! Random sequences on the real history store and on the steps of a flow,
//! against plain lists: the order of runs and of steps, the counts, and that a
//! save which fails halfway changes nothing.
//!
//! `GN_DRIVE_PROPTEST_CASES` sets the number of cases.
#![cfg(feature = "test-util")]

use gn_drive_core::container::{AppContainer, ContainerOptions};
use gn_drive_core::keychain::MemorySecureStore;
use gn_drive_core::logger::Logger;
use gn_drive_core::models::{Board, BoardEdge, BoardNode, Flow, FlowOperation, HistoryEntry};
use gn_drive_core::rclone::testing::FakeRunner;
use gn_drive_core::rpc::{Dispatcher, Options};
use gn_drive_core::store::Store;
use proptest::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;

fn cases() -> ProptestConfig {
    let set = std::env::var("GN_DRIVE_PROPTEST_CASES").ok();
    ProptestConfig {
        cases: set.and_then(|v| v.parse().ok()).unwrap_or(16),
        ..ProptestConfig::default()
    }
}

fn open(dir: &std::path::Path) -> Store {
    Store::open(dir.join("gn-drive.db").to_str().unwrap(), &Logger::quiet()).unwrap()
}

#[derive(Debug, Clone)]
enum Run {
    /// (which run, profile, second it started)
    Start(u8, u8, u8),
    /// (which run, bytes, failed)
    End(u8, u16, bool),
    /// The app starts again while these runs still live.
    Restart(Vec<u8>),
    Clear,
}

fn run() -> impl Strategy<Value = Run> {
    prop_oneof![
        5 => (0u8..12, 0u8..3, 0u8..4).prop_map(|(a, b, c)| Run::Start(a, b, c)),
        4 => (0u8..12, any::<u16>(), any::<bool>()).prop_map(|(a, b, c)| Run::End(a, b, c)),
        2 => prop::collection::vec(0u8..12, 0..3).prop_map(Run::Restart),
        1 => Just(Run::Clear),
    ]
}

/// Oldest first, as inserted.
#[derive(Debug, Clone)]
struct Row {
    id: String,
    profile: String,
    state: &'static str,
    started: String,
    bytes: i64,
}

fn newest_first(rows: &[Row], profile: Option<&str>) -> Vec<Row> {
    let mut list: Vec<(usize, Row)> = rows
        .iter()
        .cloned()
        .enumerate()
        .filter(|(_, r)| profile.is_none_or(|p| r.profile == p))
        .collect();
    // Runs of the same second: the one that started later is first.
    list.sort_by(|(i, a), (j, b)| (&b.started, j).cmp(&(&a.started, i)));
    list.into_iter().map(|(_, r)| r).collect()
}

proptest! {
    #![proptest_config(cases())]

    #[test]
    fn the_history_is_the_list_of_runs_newest_first(
        steps in prop::collection::vec(run(), 1..40),
        limit in 0i64..6,
        offset in 0i64..6,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = open(tmp.path());
        let mut rows: Vec<Row> = Vec::new();
        for step in steps {
            match step {
                Run::Start(run, profile, second) => {
                    let id = format!("r{run}");
                    if rows.iter().any(|r| r.id == id) {
                        continue;
                    }
                    let row = Row {
                        id,
                        profile: format!("p{profile}"),
                        state: "running",
                        started: format!("2026-01-01T00:00:0{second}Z"),
                        bytes: 0,
                    };
                    store.save_history(&entry(&row)).unwrap();
                    rows.push(row);
                }
                Run::End(run, bytes, failed) => {
                    let Some(row) = rows.iter_mut().find(|r| r.id == format!("r{run}")) else {
                        continue;
                    };
                    row.state = if failed { "failed" } else { "completed" };
                    row.bytes = i64::from(bytes);
                    store.save_history(&entry(row)).unwrap();
                }
                Run::Restart(live) => {
                    // What a killed app leaves is on disk already.
                    store.close();
                    store = open(tmp.path());
                    let live: Vec<String> = live.iter().map(|r| format!("r{r}")).collect();
                    store.close_interrupted_history(&live).unwrap();
                    for row in &mut rows {
                        if row.state == "running" && !live.contains(&row.id) {
                            row.state = "failed";
                        }
                    }
                }
                Run::Clear => {
                    store.clear_history().unwrap();
                    rows.clear();
                }
            }
            let seen = |list: Vec<HistoryEntry>| -> Vec<(String, String, i64)> {
                list.into_iter().map(|e| (e.id, e.state, e.bytes)).collect()
            };
            let want = |profile| -> Vec<(String, String, i64)> {
                newest_first(&rows, profile)
                    .into_iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .map(|r| (r.id, r.state.to_string(), r.bytes))
                    .collect()
            };
            prop_assert_eq!(seen(store.list_history(limit, offset).unwrap()), want(None));
            prop_assert_eq!(
                seen(store.list_history_for_profile("p1", limit, offset).unwrap()),
                want(Some("p1"))
            );
            let stats = store.history_stats().unwrap();
            prop_assert_eq!(stats.total_syncs, rows.len() as i64);
            prop_assert_eq!(stats.total_bytes, rows.iter().map(|r| r.bytes).sum::<i64>());
            let by_profile: i64 = stats.by_profile.values().map(|p| p.syncs).sum();
            prop_assert_eq!(by_profile, stats.total_syncs);
        }
    }

    /// A save that fails at any step or node leaves what was there before.
    #[test]
    fn a_save_that_fails_halfway_changes_nothing(
        steps in 1usize..6,
        broken in 0usize..6,
        same_id in any::<bool>(),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let store = open(tmp.path());
        let step = |i: usize, path: &str| FlowOperation {
            id: format!("o{i}"),
            source_path: format!("/{path}/{i}"),
            target_path: "/t".into(),
            action: "push".into(),
            ..Default::default()
        };
        let mut flow = Flow {
            id: "f".into(),
            name: "before".into(),
            operations: (0..steps).map(|i| step(i, "old")).collect(),
            ..Default::default()
        };
        store.save_flow(&mut flow).unwrap();
        let before = store.get_flow("f").unwrap();
        let broken = broken % steps;
        flow.name = "after".into();
        flow.operations = (0..steps).map(|i| step(i, "new")).collect();
        flow.operations.insert(broken + 1, step(broken, "again"));
        if !same_id {
            flow.operations[broken + 1].id.clear();
        }
        prop_assert!(store.save_flow(&mut flow).is_err());
        prop_assert_eq!(store.get_flow("f").unwrap(), before);

        let node = |id: &str| BoardNode {
            id: id.into(),
            remote_name: String::new(),
            path: "/n".into(),
            label: id.into(),
            x: 0.0,
            y: 0.0,
        };
        let mut board = Board {
            id: "b".into(),
            name: "before".into(),
            nodes: vec![node("a"), node("b")],
            edges: vec![BoardEdge { id: "e".into(), source_id: "a".into(), target_id: "b".into(), action: "push".into(), ..Default::default() }],
            ..Default::default()
        };
        store.save_board_graph(&board).unwrap();
        let before = store.load_board_graph("b").unwrap();
        board.name = "after".into();
        if same_id {
            board.edges.push(board.edges[0].clone());
        } else {
            board.nodes.push(node("a"));
        }
        prop_assert!(store.save_board_graph(&board).is_err());
        prop_assert_eq!(store.load_board_graph("b").unwrap(), before);
    }
}

#[derive(Debug, Clone)]
enum Edit {
    Add,
    Delete(usize),
    Change(usize),
    /// Put step `0` where step `1` is, then `operations.reorder`.
    Move(usize, usize),
    /// The same, saving the whole flow as the window does.
    Save(usize, usize),
    Restart,
}

fn edit() -> impl Strategy<Value = Edit> {
    let i = 0usize..8;
    prop_oneof![
        4 => Just(Edit::Add),
        2 => i.clone().prop_map(Edit::Delete),
        1 => i.clone().prop_map(Edit::Change),
        3 => (i.clone(), i.clone()).prop_map(|(a, b)| Edit::Move(a, b)),
        3 => (i.clone(), i).prop_map(|(a, b)| Edit::Save(a, b)),
        1 => Just(Edit::Restart),
    ]
}

struct App {
    container: Arc<AppContainer>,
    d: Arc<Dispatcher>,
}

impl App {
    fn open(dir: &std::path::Path) -> App {
        let container = AppContainer::new(ContainerOptions {
            config_dir: dir.to_string_lossy().into_owned(),
            portal_mode: true,
            key_store: Some(Arc::new(MemorySecureStore::new())),
            rclone_runner: Some(Arc::new(FakeRunner::new())),
            logger: Some(Logger::quiet()),
            ..Default::default()
        })
        .unwrap();
        let options = Options {
            exit_on_shutdown: false,
            ..Default::default()
        };
        let d = Dispatcher::start(container.clone(), "", options);
        App { container, d }
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.d
            .handle(method, params)
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn steps(&self) -> Vec<Value> {
        let flow = self.call("flows.get", json!({"id": "f"}));
        flow["flow"]["operations"].as_array().unwrap().clone()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.d.shutdown();
        self.container.close();
    }
}

fn entry(row: &Row) -> HistoryEntry {
    HistoryEntry {
        id: row.id.clone(),
        profile_name: row.profile.clone(),
        action: "push".into(),
        state: row.state.into(),
        started_at: row.started.clone(),
        bytes: row.bytes,
        ..Default::default()
    }
}

proptest! {
    #![proptest_config(cases())]

    /// The steps run in the order they are stored in, so that order must be the
    /// one last chosen, whatever was added, removed or moved before.
    #[test]
    fn a_flow_keeps_its_steps_in_the_order_chosen(edits in prop::collection::vec(edit(), 1..25)) {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = App::open(tmp.path());
        app.call("flows.create", json!({"id": "f", "name": "f"}));
        // (id, source) in the order they run.
        let mut model: Vec<(String, String)> = Vec::new();
        let mut made = 0;
        for edit in edits {
            let len = model.len();
            match edit {
                Edit::Add => {
                    made += 1;
                    // Ids that do not sort in the order of adding.
                    let id = format!("s{}", (made * 7) % 101);
                    let source = format!("/src/{made}");
                    app.call("operations.create", json!({"flowID": "f", "operation": {
                        "id": id, "sourcePath": source, "targetPath": "/t", "action": "push",
                    }}));
                    model.push((id, source));
                }
                Edit::Delete(i) if len > 0 => {
                    let (id, _) = model.remove(i % len);
                    app.call("operations.delete", json!({"flowID": "f", "operationID": id}));
                }
                Edit::Change(i) if len > 0 => {
                    let step = &mut model[i % len];
                    step.1.push('x');
                    app.call("operations.update", json!({"flowID": "f", "operationID": step.0,
                        "patch": {"sourcePath": step.1}}));
                }
                Edit::Move(a, b) if len > 0 => {
                    let step = model.remove(a % len);
                    model.insert(b % len, step);
                    let ids: Vec<&String> = model.iter().map(|s| &s.0).collect();
                    app.call("operations.reorder", json!({"flowID": "f", "operationIDs": ids}));
                }
                Edit::Save(a, b) if len > 0 => {
                    let mut steps = app.steps();
                    let step = steps.remove(a % len);
                    steps.insert(b % len, step);
                    for (i, step) in steps.iter_mut().enumerate() {
                        step["sortOrder"] = i.into();
                    }
                    app.call("flows.save", json!({"flow": {"id": "f", "name": "f", "operations": steps}}));
                    let step = model.remove(a % len);
                    model.insert(b % len, step);
                }
                Edit::Restart => {
                    drop(app);
                    app = App::open(tmp.path());
                }
                _ => {}
            }
            let got: Vec<(String, String)> = app
                .steps()
                .iter()
                .map(|s| (s["id"].as_str().unwrap().into(), s["sourcePath"].as_str().unwrap().into()))
                .collect();
            prop_assert_eq!(&got, &model);
        }
    }
}
