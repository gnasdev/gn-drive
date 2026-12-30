//! Screens of the whole window in gpui's headless test platform: what each
//! one shows for the engine's state, and what an action sends to it. The
//! engine is the built-in mock, scripted to fail, stay silent or lose the
//! link. No real engine, config directory or account is touched.

// i18n:off Test data and failure messages.

use crate::engine::{Backend, Engine, Frame, LinkStatus};
use crate::mock::MockBackend;
use crate::{
    AskAction, BrowseTarget, GnDriveWindow, Overlay, Panel, Selection, SettingsTab, prefs,
};
use gpui::{Entity, TestAppContext, VisualTestContext, prelude::*};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Script {
    calls: Vec<(String, Value)>,
    /// Methods answered with this error.
    fail: HashMap<String, Value>,
    /// Methods never answered.
    silent: HashSet<String>,
    /// Methods answered with this result.
    answer: HashMap<String, Value>,
    queued: VecDeque<Value>,
    link: Option<LinkStatus>,
    retries: usize,
}

struct Scripted {
    mock: MockBackend,
    script: Arc<Mutex<Script>>,
}

impl Backend for Scripted {
    fn call(&self, id: u64, method: &str, params: Value) -> Result<(), String> {
        let mut script = self.script.lock().unwrap();
        script.calls.push((method.into(), params.clone()));
        if script.silent.contains(method) {
            return Ok(());
        }
        if let Some(error) = script.fail.get(method).cloned() {
            script.queued.push_back(json!({"id": id, "error": error}));
            return Ok(());
        }
        if let Some(result) = script.answer.get(method).cloned() {
            script.queued.push_back(json!({"id": id, "result": result}));
            return Ok(());
        }
        drop(script);
        self.mock.call(id, method, params)
    }

    fn poll(&self) -> Vec<Frame> {
        let mut frames = self.mock.poll();
        let mut script = self.script.lock().unwrap();
        frames.extend(script.queued.drain(..).map(|raw| Frame { raw }));
        frames
    }

    fn status(&self) -> LinkStatus {
        self.script
            .lock()
            .unwrap()
            .link
            .clone()
            .unwrap_or(LinkStatus::Ready)
    }

    fn hello(&self) -> Option<Value> {
        self.mock.hello()
    }

    fn retry(&self) {
        self.script.lock().unwrap().retries += 1;
    }

    fn shutdown(&self) {}

    fn is_mock(&self) -> bool {
        true
    }
}

struct Screen<'a> {
    view: Entity<GnDriveWindow>,
    cx: &'a mut VisualTestContext,
    script: Arc<Mutex<Script>>,
}

/// A window on a scripted engine, before the first reply.
fn window<'a>(cx: &'a mut TestAppContext, setup: impl FnOnce(&mut Script)) -> Screen<'a> {
    let mut script = Script::default();
    setup(&mut script);
    let script = Arc::new(Mutex::new(script));
    cx.update(|cx| {
        gpui_kit::init(cx);
        ns_ui::apply_kit_theme(false, cx);
        ns_ui::keys::install_standard_actions("GN Drive", cx);
    });
    let handle = script.clone();
    let mut view = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let built = cx.new(|cx| {
            let mut this = GnDriveWindow::new(window, cx);
            this.engine = Engine::with_backend(Box::new(Scripted {
                mock: MockBackend::new(),
                script: handle,
            }));
            this
        });
        view = Some(built.clone());
        gpui_kit::component::Root::new(built, window, cx)
    });
    let mut screen = Screen {
        view: view.expect("view"),
        cx,
        script,
    };
    screen.settle();
    screen
}

/// A window past the lock screen, its first flow open.
fn unlocked(cx: &mut TestAppContext) -> Screen<'_> {
    let mut screen = window(cx, |_| {});
    screen.unlock("drive1234");
    assert!(!screen.read(|w| w.locked()), "unlocked");
    screen.quiet();
    screen.forget_calls();
    screen
}

impl Screen<'_> {
    fn settle(&mut self) {
        for _ in 0..6 {
            self.cx.executor().advance_clock(Duration::from_millis(80));
            self.cx.run_until_parked();
        }
    }

    /// The window puts off reloads by wall-clock time. One still waiting would
    /// land later, on a busy machine, over state the test has set since.
    fn quiet(&mut self) {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while self.read(|w| w.reload_at.is_some() || w.snapshot_pending || !w.pending.is_empty()) {
            assert!(std::time::Instant::now() < end, "the window never settled");
            std::thread::sleep(Duration::from_millis(20));
            self.settle();
        }
    }

    fn read<T>(&mut self, f: impl FnOnce(&GnDriveWindow) -> T) -> T {
        self.view.read_with(self.cx, |view, _| f(view))
    }

    fn act(
        &mut self,
        f: impl FnOnce(&mut GnDriveWindow, &mut gpui::Window, &mut gpui::Context<GnDriveWindow>),
    ) {
        let view = self.view.clone();
        self.cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                f(view, window, cx);
                cx.notify();
            })
        });
        self.settle();
    }

    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.settle();
    }

    fn typed(&mut self, text: &str) {
        self.cx.simulate_input(text);
        self.settle();
    }

    fn unlock(&mut self, password: &str) {
        let password = password.to_string();
        self.act(move |w, _, cx| {
            w.password_input
                .update(cx, |input, cx| input.set_text(password, cx));
            w.submit_auth(cx);
        });
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.script
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    fn forget_calls(&self) {
        self.script.lock().unwrap().calls.clear();
    }

    fn fail(&self, method: &str, code: &str, message: &str) {
        let error = json!({"code": code, "message": message});
        self.script
            .lock()
            .unwrap()
            .fail
            .insert(method.into(), error);
    }

    fn heal(&self, method: &str) {
        self.script.lock().unwrap().fail.remove(method);
    }

    fn event(&mut self, event: &str, data: Value) {
        let frame = crate::engine::emit_frame(event, data);
        self.script.lock().unwrap().queued.push_back(frame);
        self.settle();
    }

    /// The accessibility tree of the last drawn frame, after screen-reader activation.
    fn a11y_tree(&mut self) -> Value {
        self.cx.simulate_accessibility_activation();
        self.cx.update(|window, cx| window.draw(cx).clear(cx));
        let json = self
            .cx
            .update(|window, _| window.debug_a11y_tree_json())
            .expect("accessibility tree");
        serde_json::from_str(&json).expect("valid accessibility tree")
    }
}

#[gpui::test]
fn a_locked_app_shows_nothing_until_the_right_password(cx: &mut TestAppContext) {
    let mut s = window(cx, |_| {});
    assert!(s.read(|w| w.locked()));
    assert_eq!(s.read(|w| w.flows().len()), 0, "nothing while locked");

    // No password: nothing is sent.
    s.forget_calls();
    s.keys("enter");
    assert!(s.calls("auth.unlock").is_empty());

    s.typed("wrong");
    s.keys("enter");
    assert_eq!(s.calls("auth.unlock"), [json!({"password": "wrong"})]);
    assert!(s.read(|w| w.locked() && w.auth_error.is_some()));
    assert_eq!(s.read(|w| w.flows().len()), 0);

    s.unlock("drive1234");
    assert!(s.read(|w| !w.locked() && w.auth_error.is_none()));
    assert!(s.read(|w| !w.flows().is_empty() && w.selected_flow.is_some()));
}

#[gpui::test]
fn locking_takes_the_flows_and_run_state_off_the_screen(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.keys("cmd-r");
    assert!(s.read(|w| !w.runtime.flows.is_empty()), "a run is shown");

    s.keys("cmd-shift-l");
    assert!(s.read(|w| w.ask.is_some()), "asked first");
    assert!(s.calls("auth.lock").is_empty());
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert_eq!(s.calls("auth.lock").len(), 1);
    assert!(s.read(|w| w.locked()));
    assert!(s.read(|w| w.runtime.flows.is_empty() && w.flows().is_empty()));
    assert_eq!(s.read(|w| w.panel), Panel::Closed);
}

#[gpui::test]
fn a_failed_first_load_says_so_and_retry_recovers(cx: &mut TestAppContext) {
    let mut s = window(cx, |script| {
        let error = json!({"code": "store_error", "message": "database is locked"});
        script.fail.insert("state.snapshot".into(), error);
    });
    assert!(s.read(|w| w.snapshot.is_none()));
    assert!(s.read(|w| w.load_error.is_some()));
    s.heal("state.snapshot");
    s.act(|w, _, cx| {
        w.load_error = None;
        w.reload(cx);
    });
    assert!(s.read(|w| w.snapshot.is_some() && w.load_error.is_none()));
}

#[gpui::test]
fn a_failed_service_catalog_is_retryable(cx: &mut TestAppContext) {
    let mut s = window(cx, |script| {
        script.fail.insert(
            "remotes.providers".into(),
            json!({"code": "internal", "message": "catalog failed"}),
        );
    });
    s.unlock("drive1234");
    s.quiet();
    assert!(s.read(|w| w.providers_error.is_some() && !w.providers_loaded));
    assert!(s.read(|w| w.providers.is_empty()));

    s.heal("remotes.providers");
    s.act(|w, _, cx| {
        w.open_add_remote(cx);
        w.retry_providers(cx);
    });
    s.quiet();
    assert!(s.read(|w| w.providers_error.is_none() && w.providers_loaded));
    assert!(s.read(|w| !w.providers.is_empty()));
}

#[gpui::test]
fn an_empty_service_catalog_finishes_loading(cx: &mut TestAppContext) {
    let mut s = window(cx, |script| {
        script
            .answer
            .insert("remotes.providers".into(), json!({"providers": []}));
    });
    s.unlock("drive1234");
    s.quiet();
    assert!(s.read(|w| w.providers_error.is_none() && w.providers_loaded));
    assert!(s.read(|w| w.providers.is_empty()));
}

#[gpui::test]
fn silent_reads_become_retryable_errors_instead_of_endless_skeletons(cx: &mut TestAppContext) {
    let mut s = window(cx, |script| {
        script.silent.insert("state.snapshot".into());
    });
    assert!(s.read(|w| w.snapshot_pending));
    s.act(|w, _, cx| {
        for (sent, _) in w.pending.values_mut() {
            *sent = Instant::now() - crate::REQUEST_TIMEOUT - Duration::from_secs(1);
        }
        w.pump(cx);
    });
    assert!(s.read(|w| !w.snapshot_pending && w.load_error.is_some()));
    s.script.lock().unwrap().silent.clear();
    s.act(|w, _, cx| {
        w.load_error = None;
        w.reload(cx);
    });
    s.quiet();
    assert!(s.read(|w| w.snapshot.is_some() && w.load_error.is_none()));

    // The same timeout path clears every other outstanding loading flag.
    s.script.lock().unwrap().silent.insert("fs.list".into());
    s.script
        .lock()
        .unwrap()
        .silent
        .insert("remotes.providers".into());
    s.script.lock().unwrap().silent.insert("doctor".into());
    s.act(|w, _, cx| {
        w.providers.clear();
        w.providers_loaded = false;
        w.providers_error = None;
        w.browse_loading = true;
        w.browse_error = None;
        w.settings_error = None;
        let old = Instant::now() - crate::REQUEST_TIMEOUT - Duration::from_secs(1);
        w.pending.insert(9001, (old, crate::Pending::FsList));
        w.pending.insert(9002, (old, crate::Pending::Providers));
        w.pending.insert(9003, (old, crate::Pending::Doctor));
        w.pump(cx);
    });
    assert!(s.read(|w| !w.browse_loading && w.browse_error.is_some()));
    assert!(s.read(|w| w.providers_error.is_some()));
    assert!(s.read(|w| w.settings_error.is_some()));
}

#[gpui::test]
fn reduced_motion_rests_the_loading_marks(cx: &mut TestAppContext) {
    cx.update(|cx| cx.set_reduce_motion(true));
    let s = window(cx, |script| {
        script.silent.insert("state.snapshot".into());
    });
    // The starting screen shows a spinner and skeleton rows; neither may
    // schedule animation frames when reduce motion is on.
    s.cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });
    assert_eq!(
        s.cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "the loading placeholders stay still under reduced motion"
    );
}

#[gpui::test]
fn assistive_tech_can_name_the_workspace_controls(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let flow_title = s.read(|w| w.flows()[0].title());
    let node = s.read(|w| {
        let node = &w.graph.as_ref().unwrap().nodes[0];
        (node.title(), node.path.clone())
    });
    let tree = s.a11y_tree();
    let nodes = tree["nodes"].as_object().expect("nodes");
    let mut buttons = Vec::new();
    let mut labels = Vec::new();
    for node in nodes.values() {
        let aria = &node["aria"];
        let Some(label) = aria["label"].as_str() else {
            continue;
        };
        labels.push(label.to_string());
        if aria["role"] == "Button" {
            assert!(
                !label.trim().is_empty(),
                "every button needs a name: {node}"
            );
            buttons.push(label.to_string());
        }
    }
    assert!(
        labels.iter().any(|label| label.contains(&flow_title)),
        "flow row is named: {labels:?}"
    );
    assert!(
        buttons
            .iter()
            .any(|label| label.contains(&node.0) && label.contains(&node.1)),
        "node card is named: {buttons:?}"
    );
    assert!(
        buttons
            .iter()
            .any(|label| label.contains("another folder to connect")),
        "connect handle is named: {buttons:?}"
    );
}

#[gpui::test]
fn the_window_draws_every_engine_link_state_without_calling_it(cx: &mut TestAppContext) {
    let mut s = window(cx, |script| script.link = Some(LinkStatus::Starting));
    assert!(s.calls("state.snapshot").is_empty());
    for link in [
        LinkStatus::Fatal {
            code: "instance_busy".into(),
            message: "another copy holds the data".into(),
            holder: Some("GN Drive service".into()),
        },
        LinkStatus::Fatal {
            code: "engine_missing".into(),
            message: "no engine".repeat(80),
            holder: None,
        },
        LinkStatus::Restarting {
            delay: 4,
            reason: "the engine exited".into(),
        },
        LinkStatus::Stopped,
    ] {
        s.script.lock().unwrap().link = Some(link.clone());
        s.settle();
        assert_eq!(s.read(|w| w.link.clone()), link);
        assert!(s.calls("state.snapshot").is_empty(), "{link:?}");
    }
    // Once ready it loads.
    s.script.lock().unwrap().link = None;
    s.settle();
    assert!(!s.calls("state.snapshot").is_empty());
}

#[gpui::test]
fn a_new_flow_is_named_from_the_keyboard(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let before = s.read(|w| w.flows().len());
    s.keys("cmd-n");
    assert_eq!(s.read(|w| w.overlay.clone()), Overlay::NewFlow);
    s.keys("escape");
    assert_eq!(s.read(|w| w.overlay.clone()), Overlay::None);
    assert!(s.calls("flows.create").is_empty(), "escape sends nothing");

    s.keys("cmd-n");
    s.act(|w, window, cx| {
        w.new_flow_input.update(cx, |input, cx| {
            input.set_text("Weekly backup", cx);
            gpui::Focusable::focus_handle(input, cx).focus(window, cx);
        });
        w.submit_new_flow(cx);
    });
    let sent = s.calls("flows.create");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["name"], "Weekly backup");
    assert_eq!(s.read(|w| w.flows().len()), before + 1);
}

#[gpui::test]
fn a_save_that_fails_keeps_the_edit(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.fail("flows.save", "store_error", "disk is full");
    s.act(|w, _, cx| {
        w.flow_name_input
            .update(cx, |input, cx| input.set_text("Renamed", cx));
        if let Some(draft) = &mut w.draft {
            draft.name = "Renamed".into();
            w.dirty = true;
        }
    });
    s.keys("cmd-s");
    assert_eq!(s.calls("flows.save").len(), 1);
    assert!(s.read(|w| w.dirty), "still unsaved");
    assert_eq!(
        s.read(|w| w.draft.as_ref().unwrap().name.clone()),
        "Renamed"
    );
    // A failed save does not run the old flow.
    s.keys("cmd-r");
    assert!(s.calls("flows.execute").is_empty());

    s.heal("flows.save");
    s.keys("cmd-s");
    assert!(s.read(|w| !w.dirty));
    let sent = s.calls("flows.save");
    assert_eq!(sent.last().unwrap()["flow"]["name"], "Renamed");
}

#[gpui::test]
fn switching_away_from_an_edit_asks_first(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let (first, second) = s.read(|w| {
        let flows = w.flows();
        (flows[0].id.clone(), flows[1].id.clone())
    });
    s.act(|w, _, cx| {
        w.flow_name_input
            .update(cx, |input, cx| input.set_text("Edited", cx));
        w.draft.as_mut().unwrap().name = "Edited".into();
        w.dirty = true;
    });
    let other = second.clone();
    s.act(move |w, _, cx| w.pick_flow(other, cx));
    assert_eq!(s.read(|w| w.selected_flow.clone()), Some(first.clone()));
    assert!(s.read(|w| matches!(w.ask, Some((_, AskAction::SwitchFlow { .. })))));
    s.keys("escape");
    assert!(s.read(|w| w.ask.is_none() && w.dirty));
    assert_eq!(s.read(|w| w.draft.as_ref().unwrap().name.clone()), "Edited");

    let other = second.clone();
    s.act(move |w, _, cx| w.pick_flow(other, cx));
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert_eq!(s.read(|w| w.selected_flow.clone()), Some(second));
    assert!(s.read(|w| !w.dirty));
    assert!(s.calls("flows.save").is_empty(), "discarded, not saved");
}

/// A folder path is applied when the field is left. Discarding must drop what
/// was typed too, or the question comes back for ever.
#[gpui::test]
fn discarding_a_half_typed_folder_path_switches_the_flow(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let second = s.read(|w| w.flows()[1].id.clone());
    let node = s.read(|w| w.graph.as_ref().unwrap().nodes[0].id.clone());
    s.act(move |w, window, cx| {
        w.select_node(node, cx);
        w.prepare_form_fields(window, cx);
    });
    s.act(|w, _, cx| {
        w.node_path_input
            .update(cx, |input, cx| input.set_text("/half/typed", cx));
    });
    let other = second.clone();
    s.act(move |w, _, cx| w.pick_flow(other, cx));
    assert!(s.read(|w| w.ask.is_some()));
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert!(s.read(|w| w.ask.is_none()), "asked again");
    assert_eq!(s.read(|w| w.selected_flow.clone()), Some(second));
}

#[gpui::test]
fn deleting_a_flow_sends_nothing_until_confirmed(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let id = s.read(|w| w.selected_flow.clone().unwrap());
    s.act(|w, _, cx| w.delete_selected_flow(cx));
    s.keys("escape");
    assert!(s.calls("flows.delete").is_empty());
    s.act(|w, _, cx| w.delete_selected_flow(cx));
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert_eq!(s.calls("flows.delete"), [json!({"id": id})]);
    assert!(s.read(|w| w.flows().iter().all(|f| f.id != id)));
}

#[gpui::test]
fn a_run_asks_before_an_empty_source_and_confirms_that_connection_only(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let id = s.read(|w| w.selected_flow.clone().unwrap());
    s.script.lock().unwrap().answer.insert(
        "flows.execute".into(),
        json!({"flowID": id, "status": "running"}),
    );
    s.keys("cmd-r");
    assert_eq!(
        s.calls("flows.execute"),
        [json!({"id": id, "allowEmptySource": []})]
    );
    // A run this window did not start never asks.
    let empty = crate::format::EMPTY_SOURCE;
    s.event(
        "flow:execution",
        json!({"flowID": "other", "opID": "O1", "status": "failed", "error": empty}),
    );
    assert!(s.read(|w| w.ask.is_none()));
    s.event(
        "flow:execution",
        json!({"flowID": id, "opID": "O1", "status": "failed", "error": empty}),
    );
    assert!(s.read(|w| matches!(w.ask, Some((_, AskAction::RunEmptySource(_))))));
    assert_eq!(s.calls("flows.execute").len(), 1, "not yet run again");
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert_eq!(
        s.calls("flows.execute").last().unwrap(),
        &json!({"id": id, "allowEmptySource": ["O1"]})
    );
}

#[gpui::test]
fn a_running_flow_can_be_stopped_and_not_edited(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let id = s.read(|w| w.selected_flow.clone().unwrap());
    s.keys("cmd-r");
    assert!(s.read(|w| w.selected_running() && w.busy));
    s.forget_calls();
    s.keys("cmd-s");
    s.keys("cmd-r");
    s.act(|w, _, cx| w.delete_selected_flow(cx));
    s.act(|w, _, cx| w.confirm_ask(cx));
    s.act(|w, _, cx| w.open_browse(BrowseTarget::NodePath("n".into()), "/".into(), cx));
    assert!(s.calls("flows.save").is_empty());
    assert!(s.calls("flows.execute").is_empty());
    assert!(s.calls("fs.list").is_empty());
    assert!(s.read(|w| w.overlay == Overlay::None));
    s.keys("cmd-.");
    assert_eq!(s.calls("flows.stop"), [json!({"id": id})]);
    s.settle();
    assert!(s.read(|w| !w.selected_running()));
}

/// This Mac's view keeps working behind another machine's, menus follow the
/// one on screen, and what changes something there names it first.
#[gpui::test]
fn another_machine_gets_a_view_of_its_own(cx: &mut TestAppContext) {
    let box_ = || ns_ui::Machine::parse("box").ok();
    cx.update(gpui_kit::init);
    let task = cx.update(|cx| ns_ui::open_main_window("GN Drive", cx, GnDriveWindow::new));
    cx.run_until_parked();
    let (window, app) = cx.foreground_executor().block_test(task).expect("window");
    let mut s = Screen {
        view: cx.read_entity(&app, |app, _| app.view.clone()),
        cx: VisualTestContext::from_window(window, cx).into_mut(),
        script: Arc::default(),
    };
    let here = s.view.clone();
    s.settle();
    s.unlock("drive1234");
    s.quiet();
    s.act(|w, _, _| w.dirty = true);

    // Leaving this Mac loses nothing, so nothing is asked.
    s.act(move |w, _, cx| w.leave_for(box_(), cx));
    let there = app.read_with(s.cx, |app, _| app.view.clone());
    assert_ne!(there, here);
    assert!(here.read_with(s.cx, |w, _| w.dirty && w.engine.status().is_ready()));

    s.view = there.clone();
    s.settle();
    s.unlock("drive1234");
    s.quiet();
    // ⌘R goes to the machine on screen, and asks.
    s.keys("cmd-r");
    assert!(s.read(|w| matches!(w.ask, Some((_, AskAction::RunThere { .. })))));
    assert!(s.read(|w| w.ask.as_ref().unwrap().0.message.contains("box")));
    assert!(s.read(|w| !w.any_running()));
    // The flow it named is deleted there and another one opens in its place:
    // the yes is not for that one.
    let asked = s.read(|w| w.selected_flow.clone().unwrap());
    s.act(|w, _, cx| {
        let mut without = w.snapshot.clone().unwrap();
        without
            .flows
            .retain(|flow| Some(&flow.id) != w.selected_flow.as_ref());
        w.apply_snapshot(without, cx);
    });
    assert!(s.read(|w| w.draft.as_ref().is_some_and(|flow| flow.id != asked)));
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert!(s.read(|w| !w.any_running()));
    s.keys("cmd-r");
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert!(s.read(|w| w.any_running()));
    assert!(here.read_with(s.cx, |w, _| !w.any_running() && w.ask.is_none()));

    // The service there is not stopped by one click, and no local path is sent.
    s.act(|w, _, cx| w.service_action("service.stop", "", cx));
    assert!(s.read(|w| matches!(w.ask, Some((_, AskAction::Service { .. })))));
    s.act(|w, _, _| w.ask = None);

    // Leaving ends the run there, so it asks. Then the first view is back.
    s.act(|w, _, cx| w.leave_for(None, cx));
    assert_eq!(app.read_with(s.cx, |app, _| app.view.clone()), there);
    assert!(s.read(|w| matches!(w.ask, Some((_, AskAction::OpenMachine(None))))));
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert_eq!(app.read_with(s.cx, |app, _| app.view.clone()), here);
    s.view = here;
    s.settle();
    assert!(s.read(|w| w.dirty && w.machine.is_none()));
    s.keys("cmd-,");
    assert!(s.read(|w| w.panel == Panel::Settings));
}

#[gpui::test]
fn a_run_the_engine_refuses_is_reported_and_not_shown_as_running(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.fail("flows.execute", "flow_busy", "flow is already running");
    s.keys("cmd-r");
    assert!(s.read(|w| !w.busy && w.started_run.is_none() || !w.selected_running()));
    assert!(s.read(|w| w.toasts.get() > 0), "said so");
}

#[gpui::test]
fn every_page_and_settings_tab_opens_and_asks_for_what_it_shows(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.keys("cmd-,");
    assert_eq!(s.read(|w| w.panel), Panel::Settings);
    for (tab, method) in [
        (SettingsTab::General, None),
        (SettingsTab::Service, Some("service.status")),
        (SettingsTab::History, Some("history.list")),
        (SettingsTab::Logs, Some("logs.read")),
        (SettingsTab::About, None),
    ] {
        s.act(move |w, _, cx| w.pick_settings_tab(tab, cx));
        if let Some(method) = method {
            assert!(!s.calls(method).is_empty(), "{tab:?} asks for {method}");
        }
    }
    s.keys("cmd-shift-r");
    assert_eq!(s.read(|w| w.panel), Panel::Remotes);
    assert!(!s.read(|w| w.remotes().is_empty()));
    s.keys("cmd-shift-r");
    assert_eq!(s.read(|w| w.panel), Panel::Closed);
}

#[gpui::test]
fn history_and_logs_show_a_failure_and_empty_lists(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.fail("history.list", "store_error", "no such table");
    s.fail("logs.read", "internal", "log buffer gone");
    s.fail("doctor", "internal", "doctor failed");
    s.act(|w, _, cx| {
        w.set_panel(Panel::Settings, cx);
        w.pick_settings_tab(SettingsTab::History, cx);
    });
    assert!(s.read(|w| w.history_error.is_some()));
    s.act(|w, _, cx| w.pick_settings_tab(SettingsTab::Logs, cx));
    assert!(s.read(|w| w.logs_error.is_some()));
    for method in ["history.list", "logs.read", "doctor"] {
        s.heal(method);
    }
    s.script
        .lock()
        .unwrap()
        .answer
        .insert("history.list".into(), json!({"entries": []}));
    s.act(|w, _, cx| w.pick_settings_tab(SettingsTab::History, cx));
    assert!(s.read(|w| w.history_error.is_none() && w.history.is_empty()));
}

#[gpui::test]
fn what_cannot_be_undone_in_settings_asks_first(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.act(|w, _, cx| w.set_panel(Panel::Settings, cx));
    for (action, method) in [
        (AskAction::ClearHistory, "history.clear"),
        (AskAction::UninstallService, "service.uninstall"),
        (AskAction::ApplyUpdate, "update.apply"),
    ] {
        s.act(move |w, _, cx| w.run_ask(action, cx));
        assert_eq!(s.calls(method).len(), 1, "{method}");
    }
    s.act(|w, _, cx| w.run_ask(AskAction::RemovePassword, cx));
    assert_eq!(s.read(|w| w.overlay.clone()), Overlay::RemovePassword);
    assert!(
        s.calls("auth.removePassword").is_empty(),
        "needs the password"
    );
}

#[gpui::test]
fn settings_switches_send_every_setting(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.act(|w, _, cx| w.set_panel(Panel::Settings, cx));
    let before = s.read(|w| w.app_settings().notifications_enabled);
    s.act(move |w, _, cx| w.set_setting("notificationsEnabled", !before, cx));
    let sent = s.calls("settings.set").pop().unwrap();
    assert_eq!(sent["settings"]["notificationsEnabled"], !before);
    for key in ["debugMode", "minimizeToTray", "startAtLogin"] {
        assert!(sent["settings"][key].is_boolean(), "{key}");
        s.act(move |w, _, cx| w.set_setting(key, true, cx));
        assert_eq!(
            s.calls("settings.set").pop().unwrap()["settings"][key],
            true
        );
    }
}

#[gpui::test]
fn a_new_password_must_be_long_enough_before_it_is_sent(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.act(|w, _, cx| {
        w.new_password_input
            .update(cx, |input, cx| input.set_text("abc", cx));
        w.submit_change_password(cx);
    });
    assert!(s.calls("auth.changePassword").is_empty());
    assert!(s.read(|w| w.password_error.is_some()));
    s.act(|w, _, cx| {
        w.old_password_input
            .update(cx, |input, cx| input.set_text("drive1234", cx));
        w.new_password_input
            .update(cx, |input, cx| input.set_text("abcd", cx));
        w.submit_change_password(cx);
    });
    assert_eq!(
        s.calls("auth.changePassword"),
        [json!({"oldPassword": "drive1234", "newPassword": "abcd"})]
    );
}

#[gpui::test]
fn the_first_password_is_typed_twice(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    // A data set without a password.
    s.act(|w, _, _| {
        let auth = &mut w.snapshot.as_mut().unwrap().auth;
        auth.setup = false;
        auth.enabled = false;
    });
    s.keys("cmd-shift-l");
    assert!(s.read(|w| w.ask.is_none()), "nothing to lock");
    s.act(|w, _, cx| w.open_set_password(cx));
    assert_eq!(s.read(|w| w.overlay.clone()), Overlay::SetPassword);
    let type_both = |s: &mut Screen, first: &'static str, second: &'static str| {
        s.act(move |w, _, cx| {
            w.password_input
                .update(cx, |input, cx| input.set_text(first, cx));
            w.confirm_input
                .update(cx, |input, cx| input.set_text(second, cx));
            w.submit_auth(cx);
        });
    };
    type_both(&mut s, "abc", "abc");
    type_both(&mut s, "abcd", "abce");
    assert!(s.calls("auth.setup").is_empty());
    assert!(s.read(|w| w.auth_error.is_some()));
    type_both(&mut s, "abcd", "abcd");
    assert_eq!(s.calls("auth.setup"), [json!({"password": "abcd"})]);
}

#[gpui::test]
fn adding_an_account_checks_the_form_and_shows_a_failure(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.keys("cmd-shift-r");
    s.act(|w, _, cx| w.open_add_remote(cx));
    s.act(|w, _, cx| {
        w.overlay = Overlay::AddRemote;
        w.submit_add_remote(cx);
    });
    assert!(s.read(|w| w.add_error.is_some()), "no service chosen");
    s.act(|w, window, cx| w.pick_provider("sftp", window, cx));
    s.act(|w, _, cx| w.submit_add_remote(cx));
    assert!(s.read(|w| w.add_error.is_some()), "no name");
    s.act(|w, _, cx| {
        w.add_name_input
            .update(cx, |input, cx| input.set_text("box", cx));
        w.submit_add_remote(cx);
    });
    assert!(
        s.read(|w| w.add_error.is_some()),
        "a required field is empty"
    );
    assert!(s.calls("remotes.add").is_empty());

    s.fail(
        "remotes.add",
        "rclone_failed",
        "handshake failed: no route to host",
    );
    s.act(|w, _, cx| {
        for (i, input) in w.add_fields.values().enumerate() {
            input.update(cx, |input, cx| input.set_text(format!(" v{i} "), cx));
        }
        w.submit_add_remote(cx);
    });
    let sent = s.calls("remotes.add");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["name"], "box");
    assert_eq!(sent[0]["type"], "sftp");
    assert!(
        s.read(|w| w.add_error.is_some() && !w.add_busy),
        "can try again"
    );
    assert_eq!(s.read(|w| w.overlay.clone()), Overlay::AddRemote);

    s.heal("remotes.add");
    s.act(|w, _, cx| w.submit_add_remote(cx));
    assert!(s.read(|w| w.remotes().iter().any(|r| r.name == "box")));
}

#[gpui::test]
fn one_authorization_at_a_time_and_none_starts_again_by_itself(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.keys("cmd-shift-r");
    s.act(|w, _, cx| w.open_add_remote(cx));
    s.script
        .lock()
        .unwrap()
        .silent
        .insert("remotes.oauth.start".into());
    s.act(|w, window, cx| {
        w.overlay = Overlay::AddRemote;
        w.pick_provider("drive", window, cx);
        w.add_name_input
            .update(cx, |input, cx| input.set_text("mine", cx));
        w.submit_add_remote(cx);
        w.submit_add_remote(cx);
    });
    s.act(|w, _, cx| w.submit_add_remote(cx));
    assert_eq!(s.calls("remotes.oauth.start").len(), 1);
    s.keys("escape");
    assert_eq!(s.read(|w| w.overlay.clone()), Overlay::None);
    for _ in 0..5 {
        s.settle();
    }
    assert_eq!(s.calls("remotes.oauth.start").len(), 1);
}

#[gpui::test]
fn testing_and_removing_an_account(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    s.keys("cmd-shift-r");
    s.script
        .lock()
        .unwrap()
        .silent
        .insert("remotes.test".into());
    s.act(|w, _, cx| {
        w.test_remote("nas".into(), cx);
        w.test_remote("nas".into(), cx);
    });
    assert_eq!(s.calls("remotes.test").len(), 1, "one test at a time");
    s.script.lock().unwrap().silent.clear();
    s.fail("remotes.test", "rclone_failed", "token expired");
    s.act(|w, _, cx| w.test_remote("gdrive".into(), cx));
    assert!(s.read(|w| w.remote_failed.contains("gdrive")));
    assert!(s.read(|w| !w.remote_ok.contains("gdrive")));
    s.act(|w, _, cx| w.delete_remote("gdrive".into(), cx));
    assert!(s.calls("remotes.delete").is_empty(), "asked first");
    s.act(|w, _, cx| w.confirm_ask(cx));
    assert_eq!(s.calls("remotes.delete"), [json!({"name": "gdrive"})]);
}

#[gpui::test]
fn choosing_a_folder_lists_it_and_sets_the_node(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let node = s.read(|w| w.graph.as_ref().unwrap().nodes[0].id.clone());
    let id = node.clone();
    s.act(move |w, _, cx| w.open_browse(BrowseTarget::NodePath(id), "gdrive:/Photos".into(), cx));
    assert_eq!(s.calls("fs.list"), [json!({"path": "gdrive:/Photos"})]);
    assert_eq!(s.read(|w| w.browse_parent()), "gdrive:/");
    s.fail("fs.list", "rclone_failed", "directory not found");
    s.act(|w, _, cx| w.load_folder("gdrive:/Nope".into(), cx));
    assert!(s.read(|w| w.browse_error.is_some() && !w.browse_loading));
    s.heal("fs.list");
    s.act(|w, _, cx| w.load_folder("gdrive:/Photos/2025".into(), cx));
    s.act(|w, _, cx| w.apply_browse(cx));
    assert!(s.read(|w| w.overlay == Overlay::None && w.dirty));
    let id = node.clone();
    assert!(s.read(move |w| w.node(&id).unwrap().path.contains("Photos/2025")));
}

#[gpui::test]
fn a_typed_folder_path_is_chosen_without_pressing_go(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let node = s.read(|w| w.graph.as_ref().unwrap().nodes[0].id.clone());
    let opened = node.clone();
    s.act(move |w, _, cx| {
        w.open_browse(BrowseTarget::NodePath(opened), "gdrive:/Photos".into(), cx)
    });
    s.act(|w, _, cx| {
        w.browse_input
            .update(cx, |input, cx| input.set_text("gdrive:/Typed", cx));
    });
    s.act(|w, _, cx| w.apply_browse(cx));
    assert!(s.read(|w| w.overlay == Overlay::None && w.dirty));
    let id = node.clone();
    assert!(s.read(move |w| w.node(&id).unwrap().path.contains("Typed")));
}

#[gpui::test]
fn folders_and_connections_are_edited_on_the_canvas(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let count = |s: &mut Screen| {
        s.read(|w| {
            let g = w.graph.as_ref().unwrap();
            (g.nodes.len(), g.edges.len())
        })
    };
    let (nodes, edges) = count(&mut s);
    s.act(|w, _, cx| w.add_node(cx));
    assert_eq!(count(&mut s), (nodes + 1, edges));
    let (a, b) = s.read(|w| {
        let g = w.graph.as_ref().unwrap();
        (g.nodes[0].id.clone(), g.nodes.last().unwrap().id.clone())
    });
    let (source, target) = (a.clone(), b.clone());
    s.act(move |w, _, cx| w.connect_nodes(source, target, cx));
    assert_eq!(count(&mut s), (nodes + 1, edges + 1));
    // The same pair is not connected twice, nor a folder to itself.
    let (source, target) = (a.clone(), b.clone());
    s.act(move |w, _, cx| w.connect_nodes(source, target, cx));
    let same = a.clone();
    s.act(move |w, _, cx| w.connect_nodes(same.clone(), same, cx));
    assert_eq!(count(&mut s), (nodes + 1, edges + 1));

    let edge = s.read(|w| w.graph.as_ref().unwrap().edges.last().unwrap().id.clone());
    let id = edge.clone();
    s.act(move |w, window, cx| {
        w.select_edge(id, cx);
        w.prepare_form_fields(window, cx);
    });
    for action in ["bi", "bi-resync", "push"] {
        s.act(move |w, _, cx| w.set_edge_action(action, cx));
        assert_eq!(
            s.read(|w| w
                .graph
                .as_ref()
                .unwrap()
                .edges
                .last()
                .unwrap()
                .action
                .clone()),
            action
        );
    }
    for (flag, on) in [
        ("dryRun", true),
        ("checkFirst", true),
        ("deleteExcluded", false),
    ] {
        s.act(move |w, _, cx| w.set_sync_flag(flag, on, cx));
    }
    for section in [
        crate::inspector::Section::WhatToSync,
        crate::inspector::Section::Advanced,
        crate::inspector::Section::Safety,
    ] {
        s.act(move |w, _, cx| w.toggle_section(section, cx));
    }
    let id = edge.clone();
    s.act(move |w, _, cx| w.delete_edge(id, cx));
    assert_eq!(count(&mut s), (nodes + 1, edges));
    let id = b.clone();
    s.act(move |w, _, cx| w.delete_node(id, cx));
    assert_eq!(count(&mut s), (nodes, edges));
    assert!(s.read(|w| w.dirty));
}

#[gpui::test]
fn zoom_and_fit_keys_stay_within_bounds(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    for _ in 0..30 {
        s.cx.simulate_keystrokes("cmd-=");
    }
    s.settle();
    assert_eq!(s.read(|w| w.canvas.zoom), 2.0);
    for _ in 0..30 {
        s.cx.simulate_keystrokes("cmd--");
    }
    s.settle();
    assert_eq!(s.read(|w| w.canvas.zoom), 0.25);
    s.keys("cmd-0");
    assert!(s.read(|w| w.canvas.zoom > 0.25 && w.canvas.zoom <= 2.0));
    s.keys("cmd-i");
    s.keys("cmd-f");
    assert!(s.read(|w| w.search_open));
    s.typed("zzz no such flow");
    s.keys("enter");
    assert_eq!(s.read(|w| w.rail_query.clone()), "zzz no such flow");
    s.keys("escape");
}

#[gpui::test]
fn long_names_and_vietnamese_light_draw_on_every_page(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let long = "Ảnh gia đình và một cái tên rất dài ".repeat(12);
    s.act(move |w, _, _| {
        let draft = w.draft.as_mut().unwrap();
        draft.name = long;
        w.dirty = true;
    });
    s.act(|w, _, cx| w.pick_language(prefs::Language::Vietnamese, cx));
    s.act(|w, _, cx| w.set_panel(Panel::Settings, cx));
    for tab in [
        SettingsTab::General,
        SettingsTab::Service,
        SettingsTab::History,
        SettingsTab::Logs,
        SettingsTab::About,
    ] {
        s.act(move |w, _, cx| w.pick_settings_tab(tab, cx));
    }
    s.act(|w, _, cx| w.set_panel(Panel::Remotes, cx));
    s.act(|w, _, cx| w.set_panel(Panel::Remotes, cx));
    s.act(|w, _, cx| {
        w.selection = Selection::None;
        cx.notify();
    });
    s.act(|w, _, cx| w.pick_language(prefs::Language::English, cx));
}

/// What a run reports, live and after a reload: the files it will move stay
/// listed while pending, and the busy connection's card opens by itself.
#[gpui::test]
fn a_live_run_and_a_reload_both_show_the_busy_connection(cx: &mut TestAppContext) {
    let mut s = unlocked(cx);
    let flow = s.read(|w| w.selected_flow.clone().unwrap());
    let edge = s.read(|w| w.graph.as_ref().unwrap().edges[1].id.clone());
    s.act(|w, _, _| w.selection = Selection::Flow);
    let progress = json!({
        "taskID": "t1", "profileID": format!("{flow}:{edge}"), "action": "push",
        "state": "running", "totalFiles": 2,
        "transfers": [
            {"name": "waiting.txt", "status": "pending", "size": 4},
            {"name": "moving.bin", "status": "transferring", "size": 10, "progress": 40.0},
        ],
    });
    s.event("sync:progress", progress.clone());
    let e = edge.clone();
    assert_eq!(s.read(|w| w.selection.clone()), Selection::Edge(e));
    let (f, e) = (flow.clone(), edge.clone());
    let names = s.read(move |w| {
        let sync = w.op_sync(&f, &e).expect("sync of the edge");
        sync.transfers
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(names, ["waiting.txt", "moving.bin"]);
    // Another connection of the same flow does not borrow these files.
    let (f, other) = (
        flow.clone(),
        s.read(|w| w.graph.as_ref().unwrap().edges[0].id.clone()),
    );
    assert!(s.read(move |w| w.op_sync(&f, &other).is_none()));

    // A reload brings the same state back as a snapshot.
    s.act(|w, _, _| {
        w.runtime = Default::default();
        w.selection = Selection::Flow;
        w.auto_opened = None;
    });
    s.event(
        "runtime:snapshot",
        json!({"revision": 9, "flows": [{"id": flow, "status": "running",
            "ops": [{"id": edge, "status": "running"}], "sync": progress}]}),
    );
    let (f, e) = (flow.clone(), edge.clone());
    assert!(s.read(move |w| w.flow_running(&f) && w.op_sync(&f, &e).is_some()));
    s.act(|w, _, _| w.follow_edge_for_test());
    let e = edge.clone();
    assert_eq!(s.read(|w| w.selection.clone()), Selection::Edge(e));
    // An older snapshot does not undo a newer one.
    s.event("runtime:snapshot", json!({"revision": 2, "flows": []}));
    assert!(s.read(|w| !w.runtime.flows.is_empty()));
    // A failure is shown with its reason, and the flow is free again.
    s.event(
        "sync:failed",
        json!({"taskID": "t1", "profileID": format!("{flow}:{edge}"), "state": "failed",
            "errorMessage": "quota exceeded"}),
    );
    let f = flow.clone();
    assert!(s.read(move |w| !w.flow_running(&f)));
    let f = flow.clone();
    assert!(s.read(move |w| !w.runtime_flow(&f).unwrap().last_error.is_empty()));
}

/// The window on the real engine and the installed rclone, over folders in a
/// temp dir: what the screens send is what the engine takes.
#[cfg(feature = "core")]
mod real_engine {
    use super::*;
    use crate::engine::{CoreBackend, CoreConfig};
    use gn_drive_core::keychain::MemorySecureStore;
    use gn_drive_core::launchd::{LaunchctlRunner, LaunchdService};
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    struct NoLaunchctl;

    impl LaunchctlRunner for NoLaunchctl {
        fn run(&self, _: &[String]) -> Result<String, String> {
            Err("launchctl is not available in tests".into())
        }
    }

    fn rclone() -> Option<String> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join("rclone"))
            .find(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "gnd-e2e-{tag}-{}-{}",
                std::process::id(),
                crate::engine::now_ms()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open<'a>(cx: &'a mut TestAppContext, dir: &Path, rclone: &str) -> Screen<'a> {
        let backend = CoreBackend::with_config(CoreConfig {
            config_dir: dir.join("config").to_string_lossy().into_owned(),
            rclone: rclone.to_string(),
            key_store: Arc::new(MemorySecureStore::new()),
            check_legacy_app: false,
            launchd: LaunchdService::with_parts("/nonexistent", 501, Arc::new(NoLaunchctl)),
        });
        cx.update(|cx| {
            gpui_kit::init(cx);
            ns_ui::apply_kit_theme(false, cx);
        });
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let built = cx.new(|cx| {
                let mut this = GnDriveWindow::new(window, cx);
                this.engine = Engine::with_backend(Box::new(backend));
                this
            });
            view = Some(built.clone());
            gpui_kit::component::Root::new(built, window, cx)
        });
        let mut screen = Screen {
            view: view.expect("view"),
            cx,
            script: Arc::default(),
        };
        screen.wait("the engine to answer", |w| w.snapshot.is_some());
        screen
    }

    impl Screen<'_> {
        fn node_at(&mut self, path: &str) -> String {
            let path = path.to_string();
            self.read(move |w| {
                let nodes = &w.graph.as_ref().unwrap().nodes;
                nodes.iter().find(|n| n.path == path).unwrap().id.clone()
            })
        }

        fn wait(&mut self, what: &str, done: impl Fn(&GnDriveWindow) -> bool) {
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                self.settle();
                if self.read(|w| done(w) && w.pending.is_empty()) {
                    return;
                }
                assert!(Instant::now() < end, "waited for {what}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[gpui::test]
    fn a_flow_made_in_the_window_copies_files_and_is_there_after_a_restart(
        cx: &mut TestAppContext,
    ) {
        let Some(rclone) = rclone() else {
            eprintln!("skipping: rclone not on PATH");
            return;
        };
        let tmp = Temp::new("flow");
        let (from, to) = (tmp.0.join("from"), tmp.0.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("a.txt"), "a").unwrap();
        std::fs::write(to.join("old.txt"), "old").unwrap();

        let mut s = open(cx, &tmp.0, &rclone);
        s.act(|w, _, cx| {
            w.new_flow_input
                .update(cx, |input, cx| input.set_text("Backup", cx));
            w.submit_new_flow(cx);
        });
        s.wait("the new flow", |w| w.draft.is_some());
        s.act(|w, _, cx| {
            w.add_node(cx);
            w.add_node(cx);
        });
        let ids: Vec<String> = s.read(|w| {
            let nodes = &w.graph.as_ref().unwrap().nodes;
            nodes.iter().map(|n| n.id.clone()).collect()
        });
        // Choosing a folder is one user action each, with a redraw in between.
        for (id, path) in ids.into_iter().zip([from.clone(), to.clone()]) {
            s.act(move |w, _, cx| w.pick_selection(Selection::Node(id), cx));
            s.act(move |w, _, cx| {
                let text = path.to_string_lossy().into_owned();
                w.node_path_input
                    .update(cx, |input, cx| input.set_text(text, cx));
                w.pick_selection(Selection::Flow, cx);
            });
        }
        let (a, b) = (
            s.node_at(&from.to_string_lossy()),
            s.node_at(&to.to_string_lossy()),
        );
        s.act(move |w, _, cx| w.connect_nodes(a, b, cx));
        // Nothing below may run unless both sides are inside the temp dir.
        let sides = s.read(|w| {
            let ops = &w.draft.as_ref().unwrap().operations;
            (ops[0].source_path.clone(), ops[0].target_path.clone())
        });
        assert_eq!(
            sides,
            (
                from.to_string_lossy().into_owned(),
                to.to_string_lossy().into_owned()
            )
        );
        s.keys("cmd-r");
        s.wait("the run to end", |w| {
            !w.dirty && !w.busy && w.flow_status(&w.draft.as_ref().unwrap().id) == "completed"
        });
        assert_eq!(files(&to), ["a.txt"], "a mirror of the source");
        assert_eq!(files(&from), ["a.txt"]);
        s.act(|w, _, cx| {
            w.set_panel(Panel::Settings, cx);
            w.pick_settings_tab(SettingsTab::History, cx);
        });
        s.wait("history", |w| !w.history.is_empty());
        for tab in [SettingsTab::Logs, SettingsTab::Service, SettingsTab::About] {
            s.act(move |w, _, cx| w.pick_settings_tab(tab, cx));
            s.wait("the tab", |_| true);
        }
        assert!(s.read(|w| w.logs_error.is_none() && w.settings_error.is_none()));
        s.act(|w, _, cx| w.set_setting("notificationsEnabled", false, cx));
        s.wait("the setting", |_| true);

        // An emptied source asks; saying no keeps the target.
        std::fs::remove_file(from.join("a.txt")).unwrap();
        s.act(|w, _, cx| w.set_panel(Panel::Settings, cx));
        s.keys("cmd-r");
        s.wait("the question", |w| w.ask.is_some() && !w.busy);
        s.keys("escape");
        assert_eq!(files(&to), ["a.txt"]);
        s.keys("cmd-r");
        s.wait("the question again", |w| w.ask.is_some() && !w.busy);
        s.act(|w, _, cx| w.confirm_ask(cx));
        s.wait("the confirmed run", |w| {
            !w.busy && w.flow_status(&w.draft.as_ref().unwrap().id) == "completed"
        });
        assert!(files(&to).is_empty());

        // Quit, start again: the flow and the setting are there.
        s.act(|w, _, _| w.engine.shutdown());
        let mut s = open(cx, &tmp.0, &rclone);
        s.wait("the flows", |w| !w.flows().is_empty());
        assert_eq!(s.read(|w| w.flows()[0].name.clone()), "Backup");
        assert_eq!(s.read(|w| w.flows()[0].operations.len()), 1);
        assert!(s.read(|w| !w.app_settings().notifications_enabled));
        s.act(|w, _, _| w.engine.shutdown());
    }

    #[gpui::test]
    fn a_password_locks_the_data_and_an_account_is_added_tested_and_removed(
        cx: &mut TestAppContext,
    ) {
        let Some(rclone) = rclone() else {
            eprintln!("skipping: rclone not on PATH");
            return;
        };
        let tmp = Temp::new("auth");
        let shared = tmp.0.join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let mut s = open(cx, &tmp.0, &rclone);

        // An alias of a local folder: an account without any sign-in.
        s.keys("cmd-shift-r");
        s.wait("the services", |w| !w.providers.is_empty());
        s.act(|w, _, cx| w.open_add_remote(cx));
        s.wait("the dialog", |_| true);
        let target = shared.to_string_lossy().into_owned();
        s.act(move |w, window, cx| {
            w.overlay = Overlay::AddRemote;
            w.pick_provider("alias", window, cx);
            w.add_name_input
                .update(cx, |input, cx| input.set_text("disk", cx));
            w.add_fields["remote"]
                .clone()
                .update(cx, |input, cx| input.set_text(target, cx));
            w.submit_add_remote(cx);
        });
        s.wait("the account", |w| {
            w.remotes().iter().any(|r| r.name == "disk")
        });
        assert!(s.read(|w| w.add_error.is_none()));
        s.act(|w, _, cx| w.test_remote("disk".into(), cx));
        s.wait("the test", |w| w.remote_ok.contains("disk"));

        s.keys("cmd-shift-r");
        s.act(|w, _, cx| w.open_set_password(cx));
        s.act(|w, _, cx| {
            for input in [&w.password_input, &w.confirm_input] {
                input.update(cx, |input, cx| input.set_text("open sesame", cx));
            }
            w.submit_auth(cx);
        });
        s.wait("the password", |w| w.auth().setup);
        s.keys("cmd-shift-l");
        s.act(|w, _, cx| w.confirm_ask(cx));
        s.wait("the lock", |w| w.locked());
        assert!(s.read(|w| w.remotes().is_empty()));
        s.unlock("not it");
        s.wait("the refusal", |w| w.auth_error.is_some() && !w.auth_busy);
        assert!(s.read(|w| w.locked()));
        s.unlock("open sesame");
        s.wait("unlocked", |w| !w.locked() && !w.remotes().is_empty());

        s.act(|w, _, cx| {
            w.old_password_input
                .update(cx, |input, cx| input.set_text("open sesame", cx));
            w.new_password_input
                .update(cx, |input, cx| input.set_text("another one", cx));
            w.submit_change_password(cx);
        });
        // A changed password locks the app; the new one opens it.
        s.wait("the lock after the change", |w| w.locked());
        assert!(s.read(|w| w.password_error.is_none()));
        s.unlock("another one");
        s.wait("unlocked again", |w| !w.locked() && !w.remotes().is_empty());
        s.act(|w, _, cx| {
            w.remove_password_input
                .update(cx, |input, cx| input.set_text("another one", cx));
            w.submit_remove_password(cx);
        });
        s.wait("no password", |w| !w.auth().setup);
        assert!(s.read(|w| w.password_error.is_none()));

        // Browse the account, then remove it.
        s.act(|w, _, cx| w.load_folder("disk:".into(), cx));
        s.wait("the folder", |w| !w.browse_loading);
        assert!(s.read(|w| w.browse_error.is_none() && w.browse_entries.len() == 1));
        s.act(|w, _, cx| w.delete_remote("disk".into(), cx));
        s.act(|w, _, cx| w.confirm_ask(cx));
        s.wait("removed", |w| w.remotes().is_empty());
        s.act(|w, _, _| w.engine.shutdown());
    }
}
