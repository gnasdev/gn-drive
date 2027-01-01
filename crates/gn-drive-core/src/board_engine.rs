//! Board DAG execution — port of `BoardEngine.swift` / `internal/boardengine`.
//!
//! Edges are grouped into topological layers; edges inside one layer run in
//! parallel, layers run in order. Runs are tracked per board id and publish
//! `board:execution` events.

use crate::event_bus::{BusEvent, EventBus};
use crate::flow_engine::FlowEngine;
use crate::logger::Logger;
use crate::models::{Board, BoardEdge, BoardNode, JsonDict};
use crate::rclone::{
    CancellationToken, ProfileFlags, RcloneAction, SyncClient, SyncConfig, SyncFailedError,
    SyncResult, nested_by_name,
};
use crate::store::{Store, StoreError};
use crate::sync_engine::profile_flags;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;

/// Display texts match the Swift RPC messages / error descriptions.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum BoardEngineError {
    #[error("board engine is not ready")]
    NotConfigured,
    #[error("board has no nodes or edges")]
    EmptyBoard,
    #[error("board is already running")]
    AlreadyRunning,
    #[error("board is not running")]
    NotRunning,
    #[error("board run was cancelled")]
    Cancelled,
    #[error("board edge {0} references a missing node")]
    MissingNode(String),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    CompletedWithErrors(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoardRunStatus {
    pub run_id: String,
    pub board_id: String,
    /// running | completed | failed | cancelled
    pub status: String,
    pub error: String,
}

struct Run {
    id: String,
    token: CancellationToken,
    done: bool,
    err: Option<BoardEngineError>,
}

pub type EdgeProgress<'a> =
    &'a (dyn Fn(usize, usize, usize, &BoardEdge, &BoardNode, &BoardNode, Option<&str>) + Sync);

pub struct BoardEngine {
    store: Mutex<Option<Arc<Store>>>,
    sync: Mutex<Option<Arc<dyn SyncClient>>>,
    bus: EventBus,
    log: Logger,
    runs: Mutex<HashMap<String, Run>>,
}

impl BoardEngine {
    pub fn new(log: Logger, bus: EventBus) -> Arc<BoardEngine> {
        Arc::new(BoardEngine {
            store: Mutex::new(None),
            sync: Mutex::new(None),
            bus,
            log,
            runs: Mutex::new(HashMap::new()),
        })
    }

    pub fn attach(&self, store: Arc<Store>, sync: Arc<dyn SyncClient>) {
        *self.store.lock() = Some(store);
        *self.sync.lock() = Some(sync);
    }

    pub fn has_runs(&self) -> bool {
        self.runs.lock().values().any(|r| !r.done)
    }

    pub fn detach(&self) {
        *self.store.lock() = None;
        *self.sync.lock() = None;
    }

    pub fn status(&self, board_id: &str) -> Option<BoardRunStatus> {
        let runs = self.runs.lock();
        let r = runs.get(board_id)?;
        let mut st = BoardRunStatus {
            run_id: r.id.clone(),
            board_id: board_id.to_string(),
            ..Default::default()
        };
        if r.done {
            match &r.err {
                Some(BoardEngineError::Cancelled) => st.status = "cancelled".into(),
                Some(e) => {
                    st.status = "failed".into();
                    st.error = e.to_string();
                }
                None => st.status = "completed".into(),
            }
        } else {
            st.status = "running".into();
        }
        Some(st)
    }

    fn configured(&self) -> Result<(Arc<Store>, Arc<dyn SyncClient>), BoardEngineError> {
        match (self.store.lock().clone(), self.sync.lock().clone()) {
            (Some(s), Some(c)) => Ok((s, c)),
            _ => Err(BoardEngineError::NotConfigured),
        }
    }

    fn load(store: &Store, board_id: &str) -> Result<Board, BoardEngineError> {
        let b = store.load_board_graph(board_id)?;
        if b.nodes.is_empty() || b.edges.is_empty() {
            return Err(BoardEngineError::EmptyBoard);
        }
        Ok(b)
    }

    pub fn any_running(&self) -> bool {
        self.runs.lock().values().any(|r| !r.done)
    }

    /// Execute in the background; returns the run id.
    ///
    /// `allow_empty_source`: a person confirmed, for this run, that an edge
    /// whose source has no files may empty its target.
    pub fn execute(
        self: &Arc<Self>,
        board_id: &str,
        stop_on_error: bool,
        allow_empty_source: bool,
    ) -> Result<String, BoardEngineError> {
        let (store, sync) = self.configured()?;
        let b = Self::load(&store, board_id)?;

        let token = CancellationToken::new();
        let run_id = uuid::Uuid::new_v4().to_string().to_uppercase();
        {
            let mut runs = self.runs.lock();
            if runs.get(board_id).is_some_and(|r| !r.done) {
                return Err(BoardEngineError::AlreadyRunning);
            }
            runs.insert(
                board_id.to_string(),
                Run {
                    id: run_id.clone(),
                    token: token.clone(),
                    done: false,
                    err: None,
                },
            );
        }
        self.publish(board_id, "", "", "running", "");

        let me = self.clone();
        let board_id = board_id.to_string();
        let rid = run_id.clone();
        std::thread::Builder::new()
            .name(format!("board-{board_id}"))
            .spawn(move || {
                let how = Options {
                    stop_on_error,
                    allow_empty_source,
                };
                let res = me.run_board(&b, sync.as_ref(), &token, how, None);
                let err = res.err();
                if let Some(r) = me.runs.lock().get_mut(&board_id) {
                    r.done = true;
                    r.err = err.clone();
                }
                match err {
                    Some(err) => {
                        let status = if err == BoardEngineError::Cancelled {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        me.publish(&board_id, "", "", status, &err.to_string());
                        me.log.error(
                            "boardengine: finished with error",
                            &[("board", &board_id), ("err", &err.to_string())],
                        );
                    }
                    None => {
                        me.publish(&board_id, "", "", "completed", "");
                        me.log.info(
                            "boardengine: completed",
                            &[("board", &board_id), ("run", &rid)],
                        );
                    }
                }
            })
            .expect("spawn board thread");
        Ok(run_id)
    }

    /// Synchronous execution with a per-edge progress callback (used by the CLI).
    pub fn execute_sync(
        &self,
        board_id: &str,
        token: &CancellationToken,
        stop_on_error: bool,
        allow_empty_source: bool,
        on_progress: EdgeProgress<'_>,
    ) -> Result<(), BoardEngineError> {
        let (store, sync) = self.configured()?;
        let b = Self::load(&store, board_id)?;
        self.run_board(
            &b,
            sync.as_ref(),
            token,
            Options {
                stop_on_error,
                allow_empty_source,
            },
            Some(on_progress),
        )
    }

    pub fn stop(&self, board_id: &str) -> Result<(), BoardEngineError> {
        let token = {
            let runs = self.runs.lock();
            match runs.get(board_id) {
                Some(r) if !r.done => r.token.clone(),
                _ => return Err(BoardEngineError::NotRunning),
            }
        };
        token.cancel();
        Ok(())
    }

    fn run_board(
        &self,
        b: &Board,
        sync: &dyn SyncClient,
        token: &CancellationToken,
        how: Options,
        on_progress: Option<EdgeProgress<'_>>,
    ) -> Result<(), BoardEngineError> {
        let node_by_id: HashMap<&str, &BoardNode> =
            b.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        // All of them first: half a board is worse than none.
        for edge in &b.edges {
            edge_config(edge).map_err(BoardEngineError::Failed)?;
        }
        let layers = Self::topo_layers(&b.nodes, &b.edges)?;
        // Places an edge that failed, or was skipped, should have filled.
        let mut unfinished: Vec<String> = Vec::new();
        let total = b.edges.len();
        let mut base = 0usize;
        let mut first_err: Option<String> = None;

        // Within a layer the graph gives no order, but the folders may.
        let waves = layers.iter().enumerate().flat_map(|(layer_i, layer)| {
            by_folder(layer, &node_by_id)
                .into_iter()
                .map(move |wave| (layer_i, wave))
        });
        for (layer_i, layer) in waves {
            if token.is_cancelled() {
                return Err(BoardEngineError::Cancelled);
            }
            let mut resolved = Vec::with_capacity(layer.len());
            for edge in &layer {
                match (
                    node_by_id.get(edge.source_id.as_str()),
                    node_by_id.get(edge.target_id.as_str()),
                ) {
                    (Some(s), Some(d)) => resolved.push((edge, *s, *d)),
                    _ => return Err(BoardEngineError::MissingNode(edge.id.clone())),
                }
            }

            // Edges of one layer are independent: run them in parallel.
            let results: Vec<Option<Result<(), SyncFailedError>>> = std::thread::scope(|scope| {
                let handles: Vec<_> = resolved
                    .iter()
                    .enumerate()
                    .map(|(i, (edge, src, dst))| {
                        let idx = base + i + 1;
                        let (reads, _) = flow_of(edge, src, dst);
                        // A mirror of a folder that is only half there would
                        // delete the rest on its target.
                        let skip = reads
                            .iter()
                            .any(|r| unfinished.iter().any(|u| nested_by_name(r, u)));
                        scope.spawn(move || {
                            if token.is_cancelled() {
                                return None;
                            }
                            let r = if skip {
                                Err(SyncFailedError {
                                    result: SyncResult::default(),
                                    message: EDGE_SKIPPED.into(),
                                    cancelled: false,
                                })
                            } else {
                                self.publish(
                                    &b.id,
                                    &edge.source_id,
                                    &edge.id,
                                    "running",
                                    &edge.action,
                                );
                                let allow = how.allow_empty_source;
                                Self::run_edge(sync, edge, src, dst, allow, Some(token))
                            };
                            // A sync that was cancelled (stop, or the token
                            // firing mid-transfer) aborts the board run. It is
                            // not an edge failure.
                            if token.is_cancelled() || r.as_ref().err().is_some_and(|e| e.cancelled)
                            {
                                return None;
                            }
                            let msg = r.as_ref().err().map(|e| e.to_string());
                            if let Some(cb) = on_progress {
                                cb(layer_i, idx, total, edge, src, dst, msg.as_deref());
                            }
                            match &msg {
                                Some(m) => {
                                    self.publish(&b.id, &edge.source_id, &edge.id, "failed", m)
                                }
                                None => self.publish(
                                    &b.id,
                                    &edge.source_id,
                                    &edge.id,
                                    "completed",
                                    &edge.action,
                                ),
                            }
                            Some(r)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or(None))
                    .collect()
            });
            base += resolved.len();

            // Layer order (edge id) decides which error is reported first.
            let mut cancelled = false;
            for (i, res) in results.iter().enumerate() {
                match res {
                    None => cancelled = true,
                    Some(Ok(())) => {}
                    Some(Err(e)) => {
                        let (edge, src, dst) = resolved[i];
                        unfinished.extend(flow_of(edge, src, dst).1);
                        if how.stop_on_error {
                            return Err(BoardEngineError::Failed(format!(
                                "board: stopped at edge {}: {}",
                                resolved[i].0.id, e
                            )));
                        }
                        if first_err.is_none() {
                            first_err = Some(e.to_string());
                        }
                    }
                }
            }
            if cancelled {
                return Err(BoardEngineError::Cancelled);
            }
        }
        if let Some(e) = first_err {
            return Err(BoardEngineError::CompletedWithErrors(format!(
                "board: completed with errors (first: {e})"
            )));
        }
        Ok(())
    }

    fn publish(&self, board_id: &str, node_id: &str, edge_id: &str, status: &str, action: &str) {
        self.bus.publish(BusEvent::board_execution(
            board_id, node_id, edge_id, status, action,
        ));
    }

    // MARK: - Edge + topo helpers

    #[allow(clippy::result_large_err)]
    pub fn run_edge(
        sync: &dyn SyncClient,
        edge: &BoardEdge,
        src: &BoardNode,
        dst: &BoardNode,
        allow_empty_source: bool,
        token: Option<&CancellationToken>,
    ) -> Result<(), SyncFailedError> {
        let (action, flags) = edge_config(edge).map_err(|message| SyncFailedError {
            result: SyncResult::default(),
            message,
            cancelled: false,
        })?;
        let cfg = SyncConfig {
            action,
            source: node_path(src),
            dest: node_path(dst),
            profile: Some(flags),
            allow_empty_source,
            ..Default::default()
        };
        sync.sync(&cfg, None, token).map(|_| ())
    }

    /// Edges grouped by topological layer (sorted by id); error on cycle.
    pub fn topo_layers(
        nodes: &[BoardNode],
        edges: &[BoardEdge],
    ) -> Result<Vec<Vec<BoardEdge>>, BoardEngineError> {
        let mut indeg: HashMap<&str, i64> = nodes.iter().map(|n| (n.id.as_str(), 0)).collect();
        for e in edges {
            *indeg.entry(e.target_id.as_str()).or_insert(0) += 1;
        }
        let mut pending = vec![true; edges.len()];
        let mut layers: Vec<Vec<BoardEdge>> = Vec::new();
        let mut processed = 0usize;
        while processed < edges.len() {
            let mut layer: Vec<usize> = (0..edges.len())
                .filter(|&i| {
                    pending[i] && indeg.get(edges[i].source_id.as_str()).copied().unwrap_or(0) == 0
                })
                .collect();
            if layer.is_empty() {
                return Err(BoardEngineError::Failed(format!(
                    "cycle detected: {} edges could not be ordered",
                    edges.len() - processed
                )));
            }
            layer.sort_by(|&a, &b| edges[a].id.cmp(&edges[b].id));
            for &i in &layer {
                pending[i] = false;
                *indeg.entry(edges[i].target_id.as_str()).or_insert(0) -= 1;
            }
            processed += layer.len();
            layers.push(layer.into_iter().map(|i| edges[i].clone()).collect());
        }
        Ok(layers)
    }
}

#[derive(Clone, Copy)]
struct Options {
    stop_on_error: bool,
    allow_empty_source: bool,
}

/// Split a layer so that an edge which reads what another one writes runs
/// after it: nodes are told apart by id, so the graph does not see that two of
/// them are one folder, or one inside the other. Edges that fill each other's
/// source, directly or in a ring, keep running together.
fn by_folder(layer: &[BoardEdge], nodes: &HashMap<&str, &BoardNode>) -> Vec<Vec<BoardEdge>> {
    let flows: Vec<_> = layer
        .iter()
        .map(|e| {
            match (
                nodes.get(e.source_id.as_str()),
                nodes.get(e.target_id.as_str()),
            ) {
                (Some(s), Some(d)) => flow_of(e, s, d),
                // Reported when its turn comes.
                _ => Default::default(),
            }
        })
        .collect();
    let fills = |w: usize, r: usize| {
        flows[w]
            .1
            .iter()
            .any(|w| flows[r].0.iter().any(|r| nested_by_name(w, r)))
    };
    let mut left: Vec<usize> = (0..layer.len()).collect();
    let mut waves = Vec::new();
    while !left.is_empty() {
        let mut now: Vec<usize> = left
            .iter()
            .copied()
            .filter(|&r| !left.iter().any(|&w| w != r && fills(w, r) && !fills(r, w)))
            .collect();
        if now.is_empty() {
            now = left.clone();
        }
        left.retain(|i| !now.contains(i));
        waves.push(now.into_iter().map(|i| layer[i].clone()).collect());
    }
    waves
}

/// The start of what is said about an edge that was left out.
const EDGE_SKIPPED: &str =
    "skipped: an edge that fills its source did not finish, so nothing was copied or deleted";

/// What an edge does and with which settings. An edge that cannot be read as
/// it was meant does not run: taken for a plain push it would delete.
fn edge_config(edge: &BoardEdge) -> Result<(RcloneAction, ProfileFlags), String> {
    let action = RcloneAction::parse(&edge.action).ok_or_else(|| {
        format!(
            "board: edge {} has the unknown action \"{}\"; nothing was run",
            edge.id, edge.action
        )
    })?;
    let text = edge.sync_config.trim();
    let settings: JsonDict = serde_json::from_str(if text.is_empty() { "{}" } else { text })
        .map_err(|_| {
            format!(
                "board: the settings of edge {} cannot be read; nothing was run",
                edge.id
            )
        })?;
    let profile = FlowEngine::profile_from_sync_config(&settings);
    Ok((action, profile_flags(&profile)))
}

/// `(the places an edge copies from, the places it changes)`.
fn flow_of(edge: &BoardEdge, src: &BoardNode, dst: &BoardNode) -> (Vec<String>, Vec<String>) {
    let (a, b) = (node_path(src), node_path(dst));
    match RcloneAction::parse(&edge.action) {
        Some(RcloneAction::Pull) => (vec![b], vec![a]),
        Some(RcloneAction::Bi | RcloneAction::BiResync) => (vec![a.clone(), b.clone()], vec![a, b]),
        Some(RcloneAction::Move) => (vec![a.clone()], vec![a, b]),
        _ => (vec![a], vec![b]),
    }
}

fn node_path(n: &BoardNode) -> String {
    if !n.remote_name.is_empty() {
        if n.path.is_empty() || n.path == "/" {
            format!("{}:", n.remote_name)
        } else {
            format!("{}:{}", n.remote_name, n.path)
        }
    } else {
        n.path.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event_bus::{Subscriber, topic};
    use crate::rclone::{ProgressFn, SyncResult};
    use std::time::{Duration, Instant};

    fn node(id: &str) -> BoardNode {
        BoardNode {
            id: id.into(),
            remote_name: String::new(),
            path: format!("/{id}"),
            label: id.into(),
            x: 0.0,
            y: 0.0,
        }
    }
    fn edge(id: &str, s: &str, t: &str) -> BoardEdge {
        BoardEdge {
            id: id.into(),
            source_id: s.into(),
            target_id: t.into(),
            action: "push".into(),
            ..Default::default()
        }
    }
    fn ids(layers: &[Vec<BoardEdge>]) -> Vec<Vec<String>> {
        layers
            .iter()
            .map(|l| l.iter().map(|e| e.id.clone()).collect())
            .collect()
    }

    #[test]
    fn topo_simple_chain() {
        let layers = BoardEngine::topo_layers(
            &[node("a"), node("b"), node("c")],
            &[edge("e2", "b", "c"), edge("e1", "a", "b")],
        )
        .unwrap();
        assert_eq!(ids(&layers), vec![vec!["e1"], vec!["e2"]]);
    }

    #[test]
    fn topo_diamond() {
        let nodes = [node("a"), node("b"), node("c"), node("d")];
        let edges = [
            edge("e4", "c", "d"),
            edge("e2", "a", "c"),
            edge("e1", "a", "b"),
            edge("e3", "b", "d"),
        ];
        let layers = BoardEngine::topo_layers(&nodes, &edges).unwrap();
        // d has two incoming edges, but layering is by source indegree: both
        // d-bound edges wait for their source to be fully fed.
        assert_eq!(ids(&layers), vec![vec!["e1", "e2"], vec!["e3", "e4"]]);
    }

    #[test]
    fn topo_cycle_and_missing_node() {
        let e = BoardEngine::topo_layers(
            &[node("a"), node("b")],
            &[edge("e1", "a", "b"), edge("e2", "b", "a")],
        )
        .unwrap_err();
        assert_eq!(
            e,
            BoardEngineError::Failed("cycle detected: 2 edges could not be ordered".into())
        );
        // Edge to an unknown node still orders (target indegree is tracked
        // lazily); the missing node is reported at run time.
        let layers = BoardEngine::topo_layers(&[node("a")], &[edge("e1", "a", "zzz")]).unwrap();
        assert_eq!(ids(&layers), vec![vec!["e1"]]);
        // Unknown *source* has indegree 0 → ordered too.
        assert!(BoardEngine::topo_layers(&[node("a")], &[edge("e1", "q", "a")]).is_ok());
        assert!(BoardEngine::topo_layers(&[], &[]).unwrap().is_empty());
    }

    #[test]
    fn error_texts() {
        assert_eq!(
            BoardEngineError::NotConfigured.to_string(),
            "board engine is not ready"
        );
        assert_eq!(
            BoardEngineError::EmptyBoard.to_string(),
            "board has no nodes or edges"
        );
        assert_eq!(
            BoardEngineError::AlreadyRunning.to_string(),
            "board is already running"
        );
        assert_eq!(
            BoardEngineError::NotRunning.to_string(),
            "board is not running"
        );
        assert_eq!(
            BoardEngineError::MissingNode("e9".into()).to_string(),
            "board edge e9 references a missing node"
        );
    }

    // --- stub sync client ----------------------------------------------

    #[derive(Default)]
    struct StubSync {
        calls: Mutex<Vec<SyncConfig>>,
        fail_sources: Vec<String>,
        /// Edges to fail, told apart by their `parallel` setting.
        fail_edges: Vec<i64>,
        block_until_cancel: bool,
    }

    impl SyncClient for StubSync {
        fn sync(
            &self,
            cfg: &SyncConfig,
            _p: Option<ProgressFn<'_>>,
            token: Option<&CancellationToken>,
        ) -> Result<SyncResult, SyncFailedError> {
            self.calls.lock().push(cfg.clone());
            if self.block_until_cancel {
                let t = Instant::now();
                while !token.is_some_and(|t| t.is_cancelled())
                    && t.elapsed() < Duration::from_secs(5)
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                return Err(SyncFailedError {
                    result: SyncResult::default(),
                    message: "rclone: cancelled".into(),
                    cancelled: true,
                });
            }
            let edge = cfg.profile.as_ref().map_or(0, |p| p.transfers);
            if self.fail_sources.contains(&cfg.source) || self.fail_edges.contains(&edge) {
                return Err(SyncFailedError {
                    result: SyncResult::default(),
                    message: format!("boom {}", cfg.source),
                    cancelled: false,
                });
            }
            Ok(SyncResult::default())
        }
    }

    #[test]
    fn run_edge_paths_and_a_missing_action() {
        let s = StubSync::default();
        let mut e = edge("e1", "", "");
        e.action.clear();
        let src = BoardNode {
            remote_name: "r1".into(),
            path: "src".into(),
            ..node("n1")
        };
        let dst = BoardNode {
            path: "/local/dst".into(),
            ..node("n2")
        };
        // Taken for a push, an edge nobody finished would delete.
        let err = BoardEngine::run_edge(&s, &e, &src, &dst, false, None).unwrap_err();
        assert!(err.message.contains("unknown action"), "{err}");
        assert!(s.calls.lock().is_empty());
        e.action = "push".into();
        BoardEngine::run_edge(&s, &e, &src, &dst, false, None).unwrap();
        let root = BoardNode {
            remote_name: "b".into(),
            path: "/".into(),
            ..node("n3")
        };
        BoardEngine::run_edge(&s, &e, &src, &root, false, None).unwrap();
        let calls = s.calls.lock();
        assert_eq!(calls[0].source, "r1:src");
        assert_eq!(calls[0].dest, "/local/dst");
        assert_eq!(calls[0].action, RcloneAction::Push);
        assert_eq!(calls[0].profile.as_ref().unwrap().transfers, 4);
        assert_eq!(calls[1].dest, "b:");
        assert_eq!(calls[1].action, RcloneAction::Push);
    }

    #[test]
    fn run_edge_error_propagates() {
        let s = StubSync {
            fail_sources: vec!["/a".into()],
            ..Default::default()
        };
        let e = BoardEngine::run_edge(
            &s,
            &edge("e", "a", "b"),
            &node("a"),
            &node("b"),
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(e.to_string(), "boom /a");
    }

    // --- engine ---------------------------------------------------------

    struct Fx {
        _dir: tempfile::TempDir,
        eng: Arc<BoardEngine>,
        stub: Arc<StubSync>,
        sub: Subscriber,
    }

    /// a→b (e1), a→c (e2) in layer 0; b→d (e3) in layer 1.
    fn fixture(stub: StubSync) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let log = Logger::quiet();
        let store =
            Arc::new(Store::open(dir.path().join("db.db").to_str().unwrap(), &log).unwrap());
        let board = Board {
            id: "b1".into(),
            name: "B".into(),
            nodes: vec![node("a"), node("b"), node("c"), node("d")],
            edges: vec![
                edge("e1", "a", "b"),
                edge("e2", "a", "c"),
                edge("e3", "b", "d"),
            ],
            ..Default::default()
        };
        store.save_board_graph(&board).unwrap();
        let empty = Board {
            id: "empty".into(),
            name: "E".into(),
            ..Default::default()
        };
        store.save_board_graph(&empty).unwrap();
        let bus = EventBus::new();
        let sub = bus.subscribe(&[topic::BOARD_EXECUTION]);
        let stub = Arc::new(stub);
        let eng = BoardEngine::new(log, bus);
        eng.attach(store, stub.clone());
        Fx {
            _dir: dir,
            eng,
            stub,
            sub,
        }
    }

    fn drain(fx: &Fx) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        while let Some(BusEvent::BoardExecution(e)) = fx.sub.try_recv() {
            out.push((e.edge_id, e.status, e.action));
        }
        out
    }

    fn wait_status(fx: &Fx, want: &str) -> BoardRunStatus {
        let t = Instant::now();
        loop {
            if let Some(s) = fx.eng.status("b1")
                && s.status == want
            {
                return s;
            }
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "timeout waiting {want}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn not_configured_empty_missing_and_not_running() {
        let e = BoardEngine::new(Logger::quiet(), EventBus::new());
        assert_eq!(
            e.execute("x", true, false),
            Err(BoardEngineError::NotConfigured)
        );
        assert_eq!(e.stop("x"), Err(BoardEngineError::NotRunning));
        assert!(e.status("x").is_none());

        let fx = fixture(StubSync::default());
        assert_eq!(
            fx.eng.execute("empty", true, false),
            Err(BoardEngineError::EmptyBoard)
        );
        assert_eq!(
            fx.eng.execute("nope", true, false),
            Err(BoardEngineError::Store(StoreError::NotFound))
        );
        assert_eq!(fx.eng.stop("b1"), Err(BoardEngineError::NotRunning));
        fx.eng.detach();
        assert_eq!(
            fx.eng.execute("b1", true, false),
            Err(BoardEngineError::NotConfigured)
        );
    }

    #[test]
    fn execute_sync_success_layers_and_progress() {
        let fx = fixture(StubSync::default());
        let seen = Mutex::new(Vec::new());
        fx.eng
            .execute_sync(
                "b1",
                &CancellationToken::new(),
                true,
                false,
                &|layer, idx, total, e, _s, _d, err| {
                    seen.lock()
                        .push((layer, idx, total, e.id.clone(), err.is_none()));
                },
            )
            .unwrap();
        let mut seen = seen.into_inner();
        seen.sort();
        assert_eq!(
            seen,
            vec![
                (0, 1, 3, "e1".into(), true),
                (0, 2, 3, "e2".into(), true),
                (1, 3, 3, "e3".into(), true),
            ]
        );
        let evs = drain(&fx);
        let completed: Vec<_> = evs.iter().filter(|e| e.1 == "completed").collect();
        assert_eq!(completed.len(), 3);
        assert!(completed.iter().all(|e| e.2 == "push"));
        // e3 (layer 1) only starts after both layer-0 edges finished.
        let pos = |id: &str, st: &str| evs.iter().position(|e| e.0 == id && e.1 == st).unwrap();
        assert!(pos("e3", "running") > pos("e1", "completed"));
        assert!(pos("e3", "running") > pos("e2", "completed"));
    }

    #[test]
    fn stop_on_error_true_stops_after_failing_layer() {
        let fx = fixture(StubSync {
            fail_sources: vec!["/a".into()],
            ..Default::default()
        });
        let e = fx
            .eng
            .execute_sync(
                "b1",
                &CancellationToken::new(),
                true,
                false,
                &|_, _, _, _, _, _, _| {},
            )
            .unwrap_err();
        assert_eq!(
            e,
            BoardEngineError::Failed("board: stopped at edge e1: boom /a".into())
        );
        // Layer 1 (e3, source /b) never ran.
        assert!(fx.stub.calls.lock().iter().all(|c| c.source == "/a"));
        assert_eq!(fx.stub.calls.lock().len(), 2);
    }

    #[test]
    fn stop_on_error_false_continues_and_reports_first() {
        let fx = fixture(StubSync {
            fail_sources: vec!["/b".into()],
            ..Default::default()
        });
        let e = fx
            .eng
            .execute_sync(
                "b1",
                &CancellationToken::new(),
                false,
                false,
                &|_, _, _, _, _, _, _| {},
            )
            .unwrap_err();
        assert_eq!(
            e,
            BoardEngineError::CompletedWithErrors(
                "board: completed with errors (first: boom /b)".into()
            )
        );
        assert_eq!(fx.stub.calls.lock().len(), 3);
        let evs = drain(&fx);
        assert!(
            evs.iter()
                .any(|e| e.0 == "e3" && e.1 == "failed" && e.2 == "boom /b")
        );
    }

    #[test]
    fn background_execute_completes_and_reports_status() {
        let fx = fixture(StubSync::default());
        let run = fx.eng.execute("b1", true, false).unwrap();
        let st = wait_status(&fx, "completed");
        assert_eq!(st.run_id, run);
        assert_eq!(st.board_id, "b1");
        assert_eq!(st.error, "");
        let evs = drain(&fx);
        assert_eq!(evs.first().unwrap().1, "running"); // board-level
        assert_eq!(evs.first().unwrap().0, "");
        assert_eq!(evs.last().unwrap().1, "completed");
        assert_eq!(evs.last().unwrap().0, "");
        // Finished runs can be started again.
        fx.eng.execute("b1", true, false).unwrap();
    }

    #[test]
    fn background_execute_failure_status() {
        let fx = fixture(StubSync {
            fail_sources: vec!["/a".into()],
            ..Default::default()
        });
        fx.eng.execute("b1", true, false).unwrap();
        let st = wait_status(&fx, "failed");
        assert_eq!(st.error, "board: stopped at edge e1: boom /a");
    }

    #[test]
    fn stop_cancels_running_board() {
        let fx = fixture(StubSync {
            block_until_cancel: true,
            ..Default::default()
        });
        fx.eng.execute("b1", true, false).unwrap();
        assert_eq!(
            fx.eng.execute("b1", true, false),
            Err(BoardEngineError::AlreadyRunning)
        );
        let t = Instant::now();
        while fx.stub.calls.lock().len() < 2 {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
        fx.eng.stop("b1").unwrap();
        let st = wait_status(&fx, "cancelled");
        assert_eq!(st.error, "");
        let evs = drain(&fx);
        assert_eq!(evs.last().unwrap().1, "cancelled");
        assert_eq!(fx.eng.stop("b1"), Err(BoardEngineError::NotRunning));
    }

    // --- order between folders ------------------------------------------

    /// Nodes are told apart by id, folders are not: two nodes can be the same
    /// folder, or one inside another. An edge that reads what another of the
    /// same layer writes waits for it, and is left out when it failed.
    #[test]
    fn an_edge_waits_for_the_one_that_fills_the_folder_it_reads() {
        let nodes = [
            at("x", "/x"),
            at("y_in", "/y/in"),
            at("y", "/y"),
            at("z", "/z"),
        ];
        // By id, "a" would start no later than "b".
        let edges = [edge("a", "y", "z"), edge("b", "x", "y_in")];
        let stub = StubSync {
            fail_sources: vec!["/x".into()],
            ..Default::default()
        };
        for stop_on_error in [true, false] {
            stub.calls.lock().clear();
            assert!(run(&nodes, &edges, &stub, stop_on_error).is_err());
            let ran: Vec<String> = stub.calls.lock().iter().map(|c| c.source.clone()).collect();
            assert_eq!(ran, ["/x"], "stop on error: {stop_on_error}");
        }
    }

    fn at(id: &str, path: &str) -> BoardNode {
        BoardNode {
            path: path.into(),
            ..node(id)
        }
    }

    fn run(
        nodes: &[BoardNode],
        edges: &[BoardEdge],
        sync: &StubSync,
        stop_on_error: bool,
    ) -> Result<(), BoardEngineError> {
        let engine = BoardEngine::new(Logger::quiet(), EventBus::new());
        let board = Board {
            id: "b".into(),
            nodes: nodes.to_vec(),
            edges: edges.to_vec(),
            ..Default::default()
        };
        engine.run_board(
            &board,
            sync,
            &CancellationToken::new(),
            Options {
                stop_on_error,
                allow_empty_source: false,
            },
            None,
        )
    }

    /// Any board whose edges can be ordered, any folders, any of them failing:
    /// every edge runs at most once, after the edges the graph puts before it,
    /// and never while a folder it reads is only half filled.
    #[test]
    fn no_edge_runs_from_a_folder_that_was_left_half_filled() {
        use proptest::prelude::*;
        const PATHS: [&str; 6] = ["/a", "/a/in", "/b", "/b/in", "/c", "/d"];
        let case = (
            prop::collection::vec(0..PATHS.len(), 2..6),
            prop::collection::vec((0usize..8, 0usize..8, any::<bool>(), 0..3usize), 1..7),
            any::<bool>(),
        );
        proptest!(|((paths, picks, stop_on_error) in case)| {
            let nodes: Vec<BoardNode> = paths
                .iter()
                .enumerate()
                .map(|(i, &p)| at(&format!("n{i}"), PATHS[p]))
                .collect();
            let mut edges = Vec::new();
            let mut failing = Vec::new();
            for (i, &(a, b, fails, action)) in picks.iter().enumerate() {
                // From a lower node to a higher one: no cycle.
                let a = a % (nodes.len() - 1);
                let b = a + 1 + b % (nodes.len() - 1 - a);
                let mut e = edge(&format!("e{i}"), &nodes[a].id, &nodes[b].id);
                e.action = ["push", "pull", "bi"][action].into();
                if fails {
                    failing.push(e.id.clone());
                }
                edges.push(e);
            }
            // The stub tells edges apart by their settings.
            for (i, e) in edges.iter_mut().enumerate() {
                e.sync_config = format!("{{\"parallel\": {}}}", i + 1);
            }
            let stub = StubSync {
                fail_edges: edges
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| failing.contains(&e.id))
                    .map(|(i, _)| i as i64 + 1)
                    .collect(),
                ..Default::default()
            };
            let result = run(&nodes, &edges, &stub, stop_on_error);
            let ran: Vec<usize> = stub
                .calls
                .lock()
                .iter()
                .map(|c| c.profile.as_ref().unwrap().transfers as usize - 1)
                .collect();
            let node = |id: &str| nodes.iter().find(|n| n.id == id).unwrap();
            let flow = |i: usize| flow_of(&edges[i], node(&edges[i].source_id), node(&edges[i].target_id));
            let fills = |w: usize, r: usize| {
                flow(w).1.iter().any(|w| flow(r).0.iter().any(|r| nested_by_name(w, r)))
            };
            let layers = BoardEngine::topo_layers(&nodes, &edges).unwrap();
            let layer = |i: usize| layers.iter().position(|l| l.iter().any(|e| e.id == edges[i].id)).unwrap();
            let failed = |i: usize| failing.contains(&edges[i].id);
            for (n, &r) in ran.iter().enumerate() {
                prop_assert_eq!(ran.iter().filter(|&&x| x == r).count(), 1);
                for w in (0..edges.len()).filter(|&w| w != r && fills(w, r)) {
                    // Each fills what the other reads: no order can serve both.
                    if fills(r, w) || layer(w) > layer(r) {
                        continue;
                    }
                    // Three or more in a ring cannot be ordered either.
                    if layer(w) == layer(r) && in_a_ring(edges.len(), r, |a, b| layer(a) == layer(b) && fills(a, b) && !fills(b, a)) {
                        continue;
                    }
                    let before = ran[..n].contains(&w);
                    prop_assert!(before && !failed(w), "{} ran, but {} had not filled its source: {:?}", edges[r].id, edges[w].id, ran);
                }
            }
            if failing.is_empty() {
                prop_assert!(result.is_ok());
                prop_assert_eq!(ran.len(), edges.len());
            }
        });
    }

    /// Whether something `r` waits for is, through others, waiting for itself.
    fn in_a_ring(n: usize, r: usize, waits: impl Fn(usize, usize) -> bool) -> bool {
        let mut reach: Vec<Vec<bool>> = (0..n)
            .map(|a| (0..n).map(|b| a != b && waits(a, b)).collect())
            .collect();
        for k in 0..n {
            for a in 0..n {
                for b in 0..n {
                    reach[a][b] |= reach[a][k] && reach[k][b];
                }
            }
        }
        (0..n).any(|x| (x == r || reach[x][r]) && reach[x][x])
    }
}
