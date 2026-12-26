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
use std::time::Duration;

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
