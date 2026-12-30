//! Application wiring — port of `AppContainer.swift` / `internal/app`.
//!
//! Engines are built before the data plane. Store and rclone attach on
//! construction when the config is readable, and again after unlock when the
//! portal started locked.

use crate::auth::{AuthError, AuthService};
use crate::board_engine::BoardEngine;
use crate::event_bus::{BusEvent, EventBus, topic};
use crate::flow_engine::FlowEngine;
use crate::health::HealthWriter;
use crate::keychain::SecureStore;
use crate::logger::{LogMode, Logger};
use crate::paths::Paths;
use crate::rclone::{RcloneClient, RcloneError, RcloneRunner, SyncClient};
use crate::runtime_hub::RuntimeHub;
use crate::store::{Store, StoreError};
use crate::sync_engine::SyncEngine;
use crossbeam_channel::RecvTimeoutError;
use parking_lot::Mutex;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Display texts match Swift `AppError.errorDescription`.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("auth: app is locked — provide --password")]
    Locked,
    #[error("init rclone: {0}")]
    RcloneMissing(RcloneError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("{0}")]
    Io(String),
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::Io(e.to_string())
    }
}

/// Options for [`AppContainer::new`].
pub struct ContainerOptions {
    pub config_dir: String,
    pub log_mode: LogMode,
    pub rclone_binary: String,
    pub unlock_password: String,
    /// Start even while locked (the UI shows unlock; the data plane waits).
    pub portal_mode: bool,
    pub version: String,
    pub key_store: Option<Arc<dyn SecureStore>>,
    /// When set, [`RcloneClient::with_runner`] is used and binary resolution is skipped.
    pub rclone_runner: Option<Arc<dyn RcloneRunner>>,
    /// Inject a logger (tests pass `Logger::quiet()`).
    pub logger: Option<Logger>,
}

impl Default for ContainerOptions {
    fn default() -> Self {
        Self {
            config_dir: String::new(),
            log_mode: LogMode::Foreground,
            rclone_binary: String::new(),
            unlock_password: String::new(),
            portal_mode: false,
            version: "dev".into(),
            key_store: None,
            rclone_runner: None,
            logger: None,
        }
    }
}

/// Process-wide wiring of auth, engines, and the deferred data plane.
pub struct AppContainer {
    pub config: Paths,
    pub bus: EventBus,
    pub log: Logger,
    pub auth: Arc<AuthService>,
    pub sync_engine: Arc<SyncEngine>,
    pub board_engine: Arc<BoardEngine>,
    pub flow_engine: Arc<FlowEngine>,
    pub runtime: Arc<RuntimeHub>,
    pub version: String,
    pub health: Mutex<Option<HealthWriter>>,
    store: Mutex<Option<Arc<Store>>>,
    rclone: Mutex<Option<Arc<RcloneClient>>>,
    rclone_binary: Option<String>,
    rclone_runner: Option<Arc<dyn RcloneRunner>>,
    portal_mode: bool,
    mu: Mutex<()>,
}

impl AppContainer {
    pub fn new(opts: ContainerOptions) -> Result<Arc<AppContainer>, AppError> {
        let mut cfg = Paths::detect();
        if !opts.config_dir.is_empty() {
            cfg.config_dir = opts.config_dir.clone();
            cfg.log_dir = opts.config_dir;
        }
        cfg.ensure_config_dir()?;

        let log = match opts.logger {
            Some(l) => l,
            None => {
                let log = Logger::new(opts.log_mode);
                if opts.log_mode == LogMode::Service {
                    log.with("service", "gn-drive")
                } else {
                    log
                }
            }
        };

        let auth = Arc::new(AuthService::new(
            &cfg.config_dir,
            &log,
            opts.key_store.clone(),
        )?);
        if !opts.unlock_password.is_empty() {
            auth.unlock(&opts.unlock_password)?;
        }
        if !opts.portal_mode && auth.is_setup() && !auth.is_unlocked() {
            return Err(AppError::Locked);
        }
        if opts.portal_mode && auth.is_setup() && !auth.is_unlocked() {
            log.info("portal: starting locked — unlock via UI", &[]);
        }

        let version = if opts.version.is_empty() {
            "dev".to_string()
        } else {
            opts.version
        };
        let bus = EventBus::new();
        let sync_engine = SyncEngine::new(log.clone(), bus.clone());
        let board_engine = BoardEngine::new(log.clone(), bus.clone());
        let flow_engine = FlowEngine::new(log.clone(), bus.clone());
        sync_engine.set_flow_executor(flow_engine.clone());
        let runtime = RuntimeHub::new(&bus, Some(flow_engine.clone()), Some(sync_engine.clone()));

        let app = Arc::new(AppContainer {
            config: cfg,
            bus,
            log,
            auth,
            sync_engine,
            board_engine,
            flow_engine,
            runtime,
            version,
            health: Mutex::new(None),
            store: Mutex::new(None),
            rclone: Mutex::new(None),
            rclone_binary: if opts.rclone_binary.is_empty() {
                None
            } else {
                Some(opts.rclone_binary)
            },
            portal_mode: opts.portal_mode,
            rclone_runner: opts.rclone_runner,
            mu: Mutex::new(()),
        });

        if Self::can_open_data_plane(&app.auth) {
            if let Err(e) = app.open_data_plane() {
                app.runtime.close();
                app.bus.close();
                return Err(e);
            }
        } else {
            app.log.info(
                "portal: data plane deferred until unlock (encrypted config)",
                &[],
            );
        }
        Ok(app)
    }

    /// Unlocked, never-setup, or locked-with-plaintext can read sqlite/rclone now.
    fn can_open_data_plane(auth: &AuthService) -> bool {
        if !auth.is_setup() || auth.is_unlocked() {
            return true;
        }
        !auth.has_encrypted_config()
    }

    pub fn store(&self) -> Option<Arc<Store>> {
        self.store.lock().clone()
    }

    pub fn rclone(&self) -> Option<Arc<RcloneClient>> {
        self.rclone.lock().clone()
    }

    /// Open store + rclone and attach them to the engines.
    pub fn open_data_plane(&self) -> Result<(), AppError> {
        let _guard = self.mu.lock();
        if self.store.lock().is_some() {
            return Ok(());
        }

        let db_path = child(&self.config.config_dir, "gn-drive.db");
        let st = Arc::new(Store::open(&db_path, &self.log)?);
        let rclone_cfg = child(&self.config.config_dir, "rclone.conf");
        let rc = match self.open_rclone(&rclone_cfg) {
            Ok(rc) => rc,
            Err(e) => {
                st.close();
                return Err(AppError::RcloneMissing(e));
            }
        };

        // Portal processes hold the instance lock, so a `running` row is stale.
        if self.portal_mode {
            self.close_interrupted_runs(&st);
        }

        *self.store.lock() = Some(st.clone());
        *self.rclone.lock() = Some(rc.clone());
        let sync_client: Arc<dyn SyncClient> = rc.clone();
        self.sync_engine.attach(st.clone(), sync_client.clone());
        self.board_engine.attach(st.clone(), sync_client);
        self.flow_engine.attach(st, self.sync_engine.clone());
        self.log.info("data plane ready", &[("db", &db_path)]);
        Ok(())
    }

    /// Close history rows no live run owns. Only for a process that holds the
    /// instance lock: CLI one-shots write no history, so every other `running`
    /// row is from a killed process. Runs that outlived a lock are still ours.
    pub fn close_interrupted_runs(&self, store: &Store) {
        let active: Vec<String> = self
            .sync_engine
            .active_tasks()
            .into_iter()
            .map(|t| t.id)
            .collect();
        if let Err(e) = store.close_interrupted_history(&active) {
            self.log
                .warn_err("history: close interrupted runs", &e, &[]);
        }
    }

    fn open_rclone(&self, config_path: &str) -> Result<Arc<RcloneClient>, RcloneError> {
        if let Some(runner) = &self.rclone_runner {
            return Ok(Arc::new(RcloneClient::with_runner(
                runner.clone(),
                config_path,
                &self.log,
            )));
        }
        RcloneClient::new(self.rclone_binary.as_deref(), config_path, &self.log).map(Arc::new)
    }

    /// Called after auth unlock or setup — opens a deferred data plane.
    pub fn after_unlock(&self) -> Result<(), AppError> {
        self.open_data_plane()
    }

    /// Close the data plane so auth can re-encrypt config safely.
    /// The sync engine stays "running" so schedules reload on the next attach.
    pub fn before_lock(&self) {
        let _guard = self.mu.lock();
        self.sync_engine.detach();
        self.board_engine.detach();
        self.flow_engine.detach();
        self.runtime.reset();
        if let Some(st) = self.store.lock().take() {
            st.close();
        }
        // No rclone may still hold the config when it is encrypted.
        let rclone = self.rclone.lock().take();
        if let Some(rc) = rclone {
            rc.close();
        }
    }

    /// Start the service's health file and keep it telling what runs, what ran
    /// last, what failed last and when the next schedule is.
    pub fn start_health(self: &Arc<Self>) {
        let writer = HealthWriter::new(&self.config.config_dir);
        if let Err(e) = writer.start() {
            self.log.warn_err("health: not written", &e, &[]);
        }
        *self.health.lock() = Some(writer);
        let events = self.bus.subscribe(&[
            topic::SYNC_STARTED,
            topic::SYNC_COMPLETED,
            topic::SYNC_FAILED,
        ]);
        let app = Arc::downgrade(self);
        std::thread::spawn(move || {
            loop {
                let event = events.receiver().recv_timeout(Duration::from_secs(1));
                if matches!(event, Err(RecvTimeoutError::Disconnected)) {
                    return;
                }
                let Some(app) = app.upgrade() else { return };
                app.note_health(event.ok());
            }
        });
    }

    fn note_health(&self, event: Option<BusEvent>) {
        let health = self.health.lock();
        let Some(health) = health.as_ref() else {
            return;
        };
        match &event {
            Some(BusEvent::SyncCompleted(_)) => health.mark_sync(),
            Some(BusEvent::SyncFailed(e)) => health.set_last_error(&e.error_message),
            _ => {}
        }
        health.set_active_tasks(
            self.sync_engine
                .active_tasks()
                .into_iter()
                .map(|t| t.name)
                .collect(),
        );
        match self.sync_engine.next_scheduled() {
            Some(at) => health.mark_next_schedule(at),
            None => health.clear_next_schedule(),
        }
        if event.is_some() {
            let _ = health.write_now();
        }
    }

    pub fn close(&self) {
        if let Some(h) = self.health.lock().take() {
            h.stop();
        }
        // Stop in-flight syncs before the hub and the database go away.
        self.sync_engine.stop();
        self.runtime.close();
        self.bus.close();
        self.before_lock();
        self.auth.suspend();
    }
}

impl Drop for AppContainer {
    fn drop(&mut self) {
        self.close();
    }
}

fn child(dir: &str, name: &str) -> String {
    Path::new(dir).join(name).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::MemorySecureStore;
    use crate::models::{Flow, HistoryEntry};
    use crate::rclone::testing::FakeRunner;

    fn opts(dir: &std::path::Path, runner: Arc<FakeRunner>) -> ContainerOptions {
        ContainerOptions {
            config_dir: dir.to_string_lossy().into_owned(),
            portal_mode: true,
            version: "test".into(),
            key_store: Some(Arc::new(MemorySecureStore::new())),
            rclone_runner: Some(runner),
            logger: Some(Logger::quiet()),
            ..ContainerOptions::default()
        }
    }

    #[test]
    fn fake_runner_opens_data_plane_without_a_real_binary() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeRunner::new());
        let app = AppContainer::new(opts(dir.path(), runner)).unwrap();
        assert!(app.store().is_some());
        assert!(app.rclone().is_some());
        assert!(!app.sync_engine.is_running(), "start is explicit");
        assert_eq!(app.version, "test");
        assert!(dir.path().join("gn-drive.db").exists());
        app.close();
    }

    #[test]
    fn missing_binary_is_rclone_missing() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppContainer::new(ContainerOptions {
            config_dir: dir.path().to_string_lossy().into_owned(),
            rclone_binary: "/definitely/not/a/rclone-binary".into(),
            logger: Some(Logger::quiet()),
            ..ContainerOptions::default()
        });
        match app {
            Err(AppError::RcloneMissing(e)) => {
                let msg = AppError::RcloneMissing(e).to_string();
                assert!(msg.starts_with("init rclone:"), "{msg}");
            }
            Ok(_) => panic!("expected rclone missing"),
            Err(other) => panic!("unexpected {other}"),
        }
    }

    #[test]
    fn only_a_portal_closes_runs_left_running() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeRunner::new());
        let open = |portal_mode| {
            AppContainer::new(ContainerOptions {
                portal_mode,
                ..opts(dir.path(), runner.clone())
            })
            .unwrap()
        };
        let state = |app: &AppContainer| {
            app.store().unwrap().list_history(1, 0).unwrap()[0]
                .state
                .clone()
        };
        let app = open(false);
        app.store()
            .unwrap()
            .save_history(&HistoryEntry {
                id: "h".into(),
                state: "running".into(),
                ..HistoryEntry::default()
            })
            .unwrap();
        app.close();

        let cli = open(false);
        assert_eq!(state(&cli), "running");
        cli.close();
        assert_eq!(state(&open(true)), "failed");
    }

    /// Setting the first password must lose nothing: not the accounts, not
    /// the flows, not the history, with or without any of them.
    #[test]
    fn a_first_password_keeps_accounts_flows_and_history() {
        const CONF: &[u8] = b"[nas]\ntype = alias\nremote = /srv\n";
        for with_data in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let runner = Arc::new(FakeRunner::new());
            let conf = dir.path().join("rclone.conf");
            let app = AppContainer::new(opts(dir.path(), runner.clone())).unwrap();
            if with_data {
                std::fs::write(&conf, CONF).unwrap();
                let store = app.store().unwrap();
                store
                    .save_flow(&mut Flow {
                        id: "f".into(),
                        name: "Photos".into(),
                        ..Flow::default()
                    })
                    .unwrap();
                store
                    .save_history(&HistoryEntry {
                        id: "h".into(),
                        state: "completed".into(),
                        ..HistoryEntry::default()
                    })
                    .unwrap();
            }
            app.auth.setup_password("test-pass-1").unwrap();
            app.close();
            assert!(!dir.path().join("gn-drive.db").exists(), "left plaintext");
            assert!(dir.path().join("gn-drive.db.enc").exists());
            assert!(!conf.exists(), "left plaintext");

            // Twice: the second start must not mistake anything for a leftover.
            for _ in 0..2 {
                let app = AppContainer::new(opts(dir.path(), runner.clone())).unwrap();
                assert!(app.store().is_none(), "opened without the password");
                app.auth.unlock("test-pass-1").unwrap();
                app.after_unlock().unwrap();
                let store = app.store().unwrap();
                let flows = store.list_flows().unwrap();
                let history = store.list_history(10, 0).unwrap();
                if with_data {
                    assert_eq!(std::fs::read(&conf).unwrap(), CONF);
                    assert_eq!(flows.len(), 1);
                    assert_eq!(flows[0].name, "Photos");
                    assert_eq!(history.len(), 1);
                } else {
                    assert!(flows.is_empty() && history.is_empty());
                }
                app.close();
            }
        }
    }

    /// The app can die at any moment after the first password is saved: right
    /// away, with some files encrypted, or while the readable ones are removed.
    #[test]
    fn a_first_password_loses_nothing_when_the_app_dies_half_way() {
        const CONF: &str = "[nas]\ntype = alias\nremote = /srv\n";
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let runner = Arc::new(FakeRunner::new());
        let app = AppContainer::new(opts(dir.path(), runner.clone())).unwrap();
        std::fs::write(at("rclone.conf"), CONF).unwrap();
        let mut flow = Flow {
            id: "f".into(),
            name: "Photos".into(),
            ..Flow::default()
        };
        app.store().unwrap().save_flow(&mut flow).unwrap();
        let entry = HistoryEntry {
            id: "h".into(),
            state: "completed".into(),
            ..HistoryEntry::default()
        };
        app.store().unwrap().save_history(&entry).unwrap();
        app.auth.setup_password("test-pass-1").unwrap();
        let read_all = || -> std::collections::BTreeMap<String, Vec<u8>> {
            std::fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    (name, std::fs::read(e.path()).unwrap())
                })
                .collect()
        };
        // The database is open, so part of it is still in its log.
        let open = read_all();
        app.close();
        let closed = read_all();
        for (name, data) in open.iter().chain(&closed) {
            let found = data.windows(11).any(|w| w == b"test-pass-1");
            assert!(!found, "the password is in {name}");
        }
        assert!(open.contains_key("gn-drive.db") && closed.contains_key("gn-drive.db.enc"));

        let (db, conf) = ("gn-drive.db", "rclone.conf");
        let (db_enc, conf_enc) = ("gn-drive.db.enc", "rclone.conf.enc");
        let (db_aside, conf_aside) = (".gn-drive.db.lock.tmp", ".rclone.conf.lock.tmp");
        // Which files are encrypted, and what became of the readable ones.
        type State<'a> = (&'a [&'a str], &'a [(&'a str, &'a str)]);
        let states: [State; 6] = [
            (&[], &[(db, db), (conf, conf)]),
            (&[db_enc], &[(db, db), (conf, conf)]),
            (&[conf_enc], &[(db, db), (conf, conf)]),
            (&[db_enc, conf_enc], &[(db, db), (conf, conf)]),
            (&[db_enc, conf_enc], &[(db, db_aside), (conf, conf)]),
            (&[db_enc, conf_enc], &[(conf, conf_aside)]),
        ];
        for (encrypted, readable) in states {
            let copy = tempfile::tempdir().unwrap();
            let put = |name: &str, data: &[u8]| {
                std::fs::write(copy.path().join(name), data).unwrap();
            };
            put("auth.json", &open["auth.json"]);
            for name in encrypted {
                put(name, &closed[*name]);
            }
            for (from, to) in readable {
                put(to, &open[*from]);
            }
            for log in ["gn-drive.db-wal", "gn-drive.db-shm"] {
                // Folded into the database before that is encrypted.
                if let (false, Some(data)) = (encrypted.contains(&db_enc), open.get(log)) {
                    put(log, data);
                }
            }
            let app = AppContainer::new(opts(copy.path(), runner.clone())).unwrap();
            app.auth.unlock("test-pass-1").unwrap();
            app.after_unlock().unwrap();
            let store = app.store().unwrap();
            let case = format!("{encrypted:?} {readable:?}");
            assert_eq!(store.list_flows().unwrap().len(), 1, "{case}");
            assert_eq!(store.list_history(10, 0).unwrap().len(), 1, "{case}");
            let kept = std::fs::read_to_string(copy.path().join(conf)).unwrap();
            assert_eq!(kept, CONF, "{case}");
            app.close();
            assert!(!copy.path().join(conf).exists(), "{case}");
        }
    }

    #[test]
    fn portal_defers_when_locked_and_reopens_after_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(FakeRunner::new());
        let app = AppContainer::new(opts(dir.path(), runner.clone())).unwrap();
        app.auth.setup_password("test-pass-1").unwrap();
        assert!(app.store().is_some());
        app.close();

        // Fresh key store: the remembered key must not resume the session.
        let locked = AppContainer::new(ContainerOptions {
            config_dir: dir.path().to_string_lossy().into_owned(),
            portal_mode: true,
            rclone_runner: Some(runner.clone()),
            key_store: Some(Arc::new(MemorySecureStore::new())),
            logger: Some(Logger::quiet()),
            ..ContainerOptions::default()
        })
        .unwrap();
        assert!(locked.auth.is_setup());
        assert!(!locked.auth.is_unlocked());
        assert!(
            locked.store().is_none(),
            "encrypted config defers the data plane"
        );
        locked.close();

        let refused = AppContainer::new(ContainerOptions {
            config_dir: dir.path().to_string_lossy().into_owned(),
            portal_mode: false,
            rclone_runner: Some(runner.clone()),
            logger: Some(Logger::quiet()),
            ..ContainerOptions::default()
        });
        assert!(matches!(refused, Err(AppError::Locked)));
        assert_eq!(
            AppError::Locked.to_string(),
            "auth: app is locked — provide --password"
        );

        let opened = AppContainer::new(ContainerOptions {
            config_dir: dir.path().to_string_lossy().into_owned(),
            portal_mode: false,
            unlock_password: "test-pass-1".into(),
            rclone_runner: Some(runner),
            logger: Some(Logger::quiet()),
            ..ContainerOptions::default()
        })
        .unwrap();
        assert!(opened.auth.is_unlocked());
        assert!(opened.store().is_some());
        opened.before_lock();
        assert!(opened.store().is_none());
        opened.auth.unlock("test-pass-1").unwrap();
        opened.after_unlock().unwrap();
        assert!(opened.store().is_some());
        opened.close();
    }

    #[test]
    fn the_service_health_says_what_ran_failed_and_comes_next() {
        let dir = tempfile::tempdir().unwrap();
        let app = AppContainer::new(opts(dir.path(), Arc::new(FakeRunner::new()))).unwrap();
        app.sync_engine.start();
        app.start_health();
        let seen = |want: fn(&crate::health::ServiceHealth) -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let now = app.health.lock().as_ref().unwrap().snapshot();
                if want(&now) {
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "{now:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        app.sync_engine.register_schedule(&crate::models::Schedule {
            id: "s".into(),
            profile_name: "p".into(),
            cron: "@every 1h".into(),
            enabled: true,
            ..Default::default()
        });
        app.bus
            .publish(BusEvent::sync_completed("t", "p", "push", 1, 2, 0));
        app.bus
            .publish(BusEvent::SyncFailed(crate::event_bus::SyncProgressEvent {
                state: "failed".into(),
                error_message: "no network".into(),
                ..Default::default()
            }));
        seen(|h| {
            h.last_sync_at.is_some() && h.next_schedule_at.is_some() && h.last_error == "no network"
        });
        app.close();
    }
}
