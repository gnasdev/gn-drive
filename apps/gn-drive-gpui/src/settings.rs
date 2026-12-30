//! Settings: General, Service, History, Logs, and About. Each tab shows what
//! the engine last reported, a loading state until the first answer, and
//! `settings_error` when a read failed.

use crate::i18n::{t, tf};
use crate::prefs::{self, Language};
use crate::tip::tip_select;
use ns_ui::SelectOption;
use std::rc::Rc;

use gpui::{
    AnyElement, ClipboardItem, Context, HighlightStyle, SharedString, Window, div, prelude::*, px,
};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _,
    group_box::{GroupBox, GroupBoxVariants as _},
    spinner::Spinner,
    tab::TabBar,
};
use ns_ui::{Ask, IconTone, LineStyle, Tone};

use crate::format::{human_bytes, human_duration, status_color, status_label};
use crate::palette::theme;
use crate::states::{self, Region, chip};
use crate::tip::{Look, tab, tip_button, tip_button_off, tip_icon, tip_on, tip_switch};
use crate::{AskAction, GnDriveWindow, Overlay, Panel, SettingsTab, Severity};

// i18n:table
const TABS: [(SettingsTab, &str, &str, &str); 5] = [
    (
        SettingsTab::General,
        "settings",
        "General",
        "Notifications, password, and where GN Drive keeps its files",
    ),
    (
        SettingsTab::Service,
        "server",
        "Service",
        "The background service that runs scheduled flows when this window is closed",
    ),
    (
        SettingsTab::History,
        "history",
        "History",
        "Every run that has finished, with its size and time",
    ),
    (
        SettingsTab::Logs,
        "terminal",
        "Logs",
        "Health checks and the technical log, useful when something goes wrong",
    ),
    (SettingsTab::About, "globe", "About", "Version and updates"),
];
// i18n:end

/// Labelled tabs, so a narrow page never hides the words. Each has a tooltip.
pub(crate) fn tabs(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let at = TABS
        .iter()
        .position(|(tab, ..)| *tab == this.settings_tab)
        .unwrap_or(0);
    let bar = TabBar::new("settings-tabs").underline();
    let bar = if ns_ui::is_compact() {
        bar.xsmall()
    } else {
        bar.small()
    };
    bar.selected_index(at)
        .children(TABS.map(|(_, glyph, label, tip)| {
            // On a narrow window the icons would push the last words off the page.
            let glyph = if ns_ui::is_compact() { "" } else { glyph };
            tip_on(tab(glyph, t(label)), t(tip), None)
        }))
        .on_click(cx.listener(|this, index: &usize, _, cx| {
            if let Some((tab, ..)) = TABS.get(*index) {
                this.pick_settings_tab(*tab, cx);
            }
        }))
        .into_any_element()
}

/// The open tab. The page shell supplies the width and the scroll.
pub(crate) fn body(
    this: &mut GnDriveWindow,
    window: &mut Window,
    cx: &mut Context<GnDriveWindow>,
) -> AnyElement {
    if this.simulation == states::Simulation::Loading {
        return states::loading_block("settings-loading", 6);
    }
    match this.settings_tab {
        SettingsTab::General => general(this, cx),
        SettingsTab::Service => service(this, cx),
        SettingsTab::History => history(this, cx),
        SettingsTab::Logs => logs(this, window, cx),
        SettingsTab::About => about(this, cx),
    }
}

fn section_label(text: &'static str) -> gpui::Div {
    div()
        .px_2()
        .pt_2()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme().muted)
        .child(text)
}

fn working(text: &'static str) -> gpui::Div {
    div()
        .px_2()
        .flex()
        .items_center()
        .gap_2()
        .child(Spinner::new().small())
        .child(crate::text::wrap_muted(text))
}

fn column() -> gpui::Div {
    div().w_full().min_w_0().flex().flex_col().gap_2()
}

/// A muted sentence that wraps inside the settings column.
fn hint(text: impl Into<SharedString>) -> gpui::Div {
    crate::text::wrap_muted(text).px_2().py_1()
}

fn value_row(label: &str, value: impl Into<SharedString>) -> AnyElement {
    let theme = theme();
    let value = value.into();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_0p5()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .text_xs()
                .text_color(theme.muted)
                .child(label.to_string()),
        )
        .child(crate::text::wrap(value).text_xs())
        .into_any_element()
}

/// A backend id such as `database` or `rclone_config`, as a short label.
fn sentence_label(raw: &str) -> String {
    let text = raw.trim().replace('_', " ");
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => {
            let mut out = String::new();
            out.extend(first.to_uppercase());
            out.push_str(chars.as_str());
            out
        }
        None => t("Check").into(),
    }
}

fn status_words(status: &str) -> String {
    match status {
        "" | "unknown" => t("Unknown").into(),
        "ok" | "pass" | "passed" | "healthy" => t("Passed").into(),
        "info" => t("Info").into(),
        "warn" | "warning" => t("Needs attention").into(),
        "skipped" => t("Skipped").into(),
        "running" => t("Running").into(),
        "cancelled" | "canceled" => t("Stopped").into(),
        "completed" => t("Completed").into(),
        "idle" => t("Idle").into(),
        "failed" | "error" | "fail" => t("Failed").into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = String::new();
                    out.extend(first.to_uppercase());
                    out.push_str(chars.as_str());
                    out
                }
                None => t("Unknown").into(),
            }
        }
    }
}

fn error_card(message: &str, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let (sentence, code) = states::error_parts(message);
    states::error_block(
        "settings-error",
        sentence,
        states::details_tip(&code, message),
        tip_button(
            "settings-retry",
            "refresh",
            t("Retry"),
            t("Load this information again"),
            None,
            Look::Primary,
            cx.listener(|this, _, _, cx| {
                this.reload(cx);
                this.load_settings_tab(cx);
            }),
        ),
    )
}

fn card() -> GroupBox {
    GroupBox::new().fill().w_full().min_w_0()
}

fn tone_for_status(status: &str) -> Tone {
    match status {
        "ok" | "pass" | "passed" | "healthy" | "completed" => Tone::Ok,
        "warn" | "warning" | "skipped" | "cancelled" => Tone::Warn,
        "running" => Tone::Accent,
        "" | "idle" | "unknown" | "info" => Tone::Neutral,
        _ => Tone::Err,
    }
}

// i18n:table
/// The engine names its health checks in English; its ids do not change.
const CHECK_LABELS: &[(&str, &str)] = &[
    ("rclone_binary", "Rclone program"),
    ("rclone_version", "Rclone version"),
    ("config_dir", "Settings folder"),
    ("database", "Database"),
    ("auth", "Password"),
    ("remotes", "Cloud accounts"),
    ("profiles", "Profiles"),
];
// i18n:end

/// The check's name in the current language; in English, what the engine said.
fn check_label(id: &str, engine: String) -> String {
    CHECK_LABELS
        .iter()
        .find(|(known, _)| prefs::is_vi() && *known == id)
        .map_or(engine, |(_, english)| t(english).to_string())
}

// MARK: - General

/// The same three choices as View > Language.
fn language_row(cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let entity = cx.entity();
    let hint = t("Match System follows the language set in macOS.");
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_3()
        .px_2()
        .py_1()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(div().text_sm().child(t("Language")))
                .child(crate::text::wrap_muted(hint)),
        )
        .child(div().w(px(180.)).flex_shrink_0().child(tip_select(
            "set-language",
            vec![
                SelectOption::new(Language::System.key(), t("Match System")),
                SelectOption::new(Language::English.key(), "English"),
                SelectOption::new(Language::Vietnamese.key(), "Tiếng Việt"),
            ],
            Some(prefs::language().key()),
            t("Language"),
            hint,
            false,
            move |value: &SharedString, _, cx| {
                let language = Language::from_key(value);
                entity.update(cx, |this, cx| this.pick_language(language, cx));
            },
        )))
        .into_any_element()
}

fn switch_row(
    id: &'static str,
    title: &'static str,
    hint: &'static str,
    key: &'static str,
    value: bool,
    cx: &mut Context<GnDriveWindow>,
) -> AnyElement {
    let entity = cx.entity();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_3()
        .px_2()
        .py_1()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(div().text_sm().child(title))
                .child(crate::text::wrap_muted(hint)),
        )
        .child(tip_switch(id, value, false, hint, move |on, _, cx| {
            entity.update(cx, |this, cx| this.set_setting(key, on, cx));
        }))
        .into_any_element()
}

fn path_row(
    id: &'static str,
    label: &'static str,
    path: &str,
    // Finder only sees this Mac.
    here: bool,
    mono: &SharedString,
) -> AnyElement {
    let theme = theme();
    let target = path.to_string();
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(div().text_xs().text_color(theme.muted).child(label))
                .child(
                    crate::text::clip_tip(
                        SharedString::from(format!("path-text-{id}")),
                        if path.is_empty() {
                            "—".to_string()
                        } else {
                            ns_ui::display_path(path)
                        },
                        if path.is_empty() {
                            t("No path yet").to_string()
                        } else {
                            path.to_string()
                        },
                    )
                    .font_family(mono.clone())
                    .text_xs(),
                ),
        )
        .when(here && !path.is_empty(), |row| {
            row.child(tip_icon(
                id,
                "reveal",
                tf("Show “{label}” in Finder", &[("label", &label)]),
                None,
                IconTone::Quiet,
                move |_, _, _| ns_ui::reveal(&target),
            ))
        })
        .into_any_element()
}

fn general(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    if this.snapshot.is_none() {
        return match &this.load_error {
            Some(error) => error_card(error, cx),
            None => states::loading_block("settings-general-loading", 6),
        };
    }
    let settings = this.app_settings();
    let auth = this.auth();
    let paths = this.engine_paths();
    let here = this.machine.is_none();

    let mut body = column()
        .child(section_label(t("Preferences")))
        .child(language_row(cx))
        .child(switch_row(
            "set-notifications",
            t("Notifications"),
            t("Tell me when a run finishes or fails."),
            "notificationsEnabled",
            settings.notifications_enabled,
            cx,
        ))
        .child(switch_row(
            "set-debug",
            t("Debug mode"),
            t("Write extra-detailed technical logs. Turn on only if support asks you to."),
            "debugMode",
            settings.debug_mode,
            cx,
        ))
        // This Mac's window obeys this Mac's setting.
        .children(here.then(|| {
            switch_row(
                "set-tray",
                t("Hide window on close"),
                t("Closing the window only hides GN Drive, and syncs keep running. Click its Dock icon to show it again. Quit still exits."),
                "minimizeToTray",
                settings.minimize_to_tray,
                cx,
            )
        }))
        .child(section_label(t("Security")));

    if auth.enabled {
        body = body
            .child(hint(t("A password protects GN Drive.")))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .px_2()
                    .child(tip_button(
                        "set-lock",
                        "eye-off",
                        t("Lock now"),
                        t("Lock GN Drive now; you will need the password to open it again"),
                        Some("⌘⇧L"),
                        Look::Quiet,
                        cx.listener(|this, _, _, cx| {
                            this.ask = Some((
                                Ask {
                                    title: t("Lock GN Drive?").into(),
                                    message: t("You will need the password to open it again. \
                                              Running flows keep going.")
                                        .into(),
                                    confirm: t("Lock").into(),
                                    confirm_icon: "eye-off",
                                    destructive: false,
                                },
                                AskAction::Lock,
                            ));
                            cx.notify();
                        }),
                    ))
                    .child(tip_button(
                        "set-change-password",
                        "user",
                        t("Change password"),
                        t("Choose a new master password"),
                        None,
                        Look::Quiet,
                        cx.listener(|this, _, _, cx| {
                            for input in [&this.old_password_input, &this.new_password_input] {
                                input.update(cx, |input, cx| input.set_text("", cx));
                            }
                            this.password_error = None;
                            this.overlay = Overlay::ChangePassword;
                            cx.notify();
                        }),
                    ))
                    .child(tip_button(
                        "set-remove-password",
                        "trash",
                        t("Remove password"),
                        t("Stop asking for a password when GN Drive opens. You will confirm your current password first"),
                        None,
                        Look::QuietDanger,
                        cx.listener(|this, _, _, cx| {
                            this.ask = Some((
                                Ask {
                                    title: t("Remove password?").into(),
                                    message: t("GN Drive opens without a password afterwards. \
                                              You will confirm the current password next.")
                                        .into(),
                                    confirm: t("Continue").into(),
                                    confirm_icon: "trash",
                                    destructive: true,
                                },
                                AskAction::RemovePassword,
                            ));
                            cx.notify();
                        }),
                    )),
            );
    } else {
        body = body
            .child(hint(t("No password is set. GN Drive opens without one.")))
            .child(div().flex().px_2().child(tip_button(
                "set-new-password",
                "user",
                t("Set password"),
                t("Protect your cloud accounts and history with a master password"),
                None,
                Look::Quiet,
                cx.listener(|this, _, _, cx| this.open_set_password(cx)),
            )));
    }

    let mono = cx.theme().mono_font_family.clone();
    body.child(section_label(t("Files")))
        .child(path_row(
            "reveal-config",
            t("Settings folder"),
            &paths.config_dir,
            here,
            &mono,
        ))
        .child(path_row(
            "reveal-db",
            t("Run history database"),
            &paths.db_path,
            here,
            &mono,
        ))
        .child(path_row(
            "reveal-rclone",
            t("Connection settings file"),
            &paths.rclone_config_path,
            here,
            &mono,
        ))
        .child(path_row(
            "reveal-logs",
            t("Log folder"),
            &paths.log_dir,
            here,
            &mono,
        ))
        .child(path_row(
            "reveal-working",
            t("Working folder"),
            &paths.working_dir,
            here,
            &mono,
        ))
        .into_any_element()
}

// MARK: - Service

fn service(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let theme = theme();
    let mut body = column();
    if let Some(error) = &this.settings_error {
        body = body.child(error_card(error, cx));
    }
    body = body.child(section_label(t("Background service")));
    body = body.child(hint(t(
        "The background service runs your scheduled flows even when this window is closed.",
    )));

    match &this.service {
        None => {
            if this.settings_error.is_none() {
                body = body.child(working(t("Reading service status")));
                body = body.child(states::loading_block("service-skeleton", 3));
            }
        }
        Some(status) => {
            let installed = status.installed;
            let running = status.running;
            let mut chips = div().flex().flex_wrap().gap_1().px_2();
            chips = chips.child(chip(
                if installed {
                    t("Installed")
                } else {
                    t("Not installed")
                },
                if installed { Tone::Ok } else { Tone::Neutral },
            ));
            chips = chips.child(chip(
                if running { t("Running") } else { t("Stopped") },
                if running { Tone::Ok } else { Tone::Warn },
            ));
            if !status.mode.is_empty() {
                chips = chips.child(chip(sentence_label(&status.mode), Tone::Neutral));
            }
            if !status.scope.is_empty() {
                chips = chips.child(chip(sentence_label(&status.scope), Tone::Neutral));
            }
            body = body.child(chips);
            if status.locked {
                body = body.child(hint(t("Installed, not running: GN Drive is locked")));
            }
            if status.pid > 0 {
                body = body.child(value_row("PID", status.pid.to_string()));
            }
            if !status.label.is_empty() {
                body = body.child(value_row(t("Label"), status.label.clone()));
            }
            if !status.plist_path.is_empty() {
                body = body.child(path_row(
                    "reveal-plist",
                    t("Service file"),
                    &status.plist_path,
                    this.machine.is_none(),
                    &cx.theme().mono_font_family,
                ));
            }

            let mut actions = div().flex().flex_wrap().gap_2().px_2();
            if !installed {
                actions = actions.child(tip_button(
                    "service-install",
                    "download",
                    t("Install"),
                    t("Install the background service so scheduled flows run even when this window is closed"),
                    None,
                    Look::Primary,
                    cx.listener(|this, _, _, cx| {
                        this.service_action("service.install", t("Service installed"), cx)
                    }),
                ));
            } else {
                if running {
                    actions = actions
                        .child(tip_button(
                            "service-stop",
                            "stop",
                            t("Stop"),
                            t("Stop the background service. Scheduled flows pause until you start it"),
                            None,
                            Look::Quiet,
                            cx.listener(|this, _, _, cx| {
                                this.service_action("service.stop", t("Service stopped"), cx)
                            }),
                        ))
                        .child(tip_button(
                            "service-restart",
                            "restart",
                            t("Restart"),
                            t("Stop and start the background service again"),
                            None,
                            Look::Quiet,
                            cx.listener(|this, _, _, cx| {
                                this.service_action("service.restart", t("Service restarted"), cx)
                            }),
                        ));
                } else {
                    actions = actions.child(tip_button(
                        "service-start",
                        "play",
                        t("Start"),
                        t("Start the background service so scheduled flows run"),
                        None,
                        Look::Primary,
                        cx.listener(|this, _, _, cx| {
                            this.service_action("service.start", t("Service started"), cx)
                        }),
                    ));
                }
                actions = actions.child(tip_button(
                    "service-uninstall",
                    "trash",
                    t("Uninstall"),
                    t("Remove the background service. Scheduled flows stop running when GN Drive is closed"),
                    None,
                    Look::Danger,
                    cx.listener(|this, _, _, cx| {
                        this.ask = Some((
                            Ask {
                                title: t("Uninstall service?").into(),
                                message: t("Scheduled flows stop running in the background \
                                          until the service is installed again.")
                                    .into(),
                                confirm: t("Uninstall").into(),
                                confirm_icon: "trash",
                                destructive: true,
                            },
                            AskAction::UninstallService,
                        ));
                        cx.notify();
                    }),
                ));
            }
            body = body.child(actions);
        }
    }

    body = body.child(section_label(t("Health")));
    match &this.health {
        None => {
            if this.settings_error.is_none() {
                body = body.child(states::loading_block("health-skeleton", 3));
            }
        }
        Some(health) => {
            let (label, tone) = if health.locked {
                (t("Locked"), Tone::Warn)
            } else if !health.present {
                (t("No heartbeat"), Tone::Neutral)
            } else if health.stale {
                (t("Stale"), Tone::Warn)
            } else {
                (t("Healthy"), Tone::Ok)
            };
            let mut card = card().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(chip(label, tone))
                    .when(!health.service_name.is_empty(), |row| {
                        row.child(
                            div().flex_1().min_w(px(0.)).child(
                                crate::text::clip("health-service", health.service_name.clone())
                                    .text_xs()
                                    .text_color(theme.muted),
                            ),
                        )
                    }),
            );
            if !health.last_error.is_empty() {
                let explained = crate::format::explain("", &health.last_error);
                let full = if explained.text == health.last_error {
                    explained.text.clone()
                } else {
                    tf(
                        "{1}\nDetails: {2}",
                        &[("1", &explained.text), ("2", &health.last_error)],
                    )
                };
                card = card.child(crate::text::wrap_err_tip(
                    "health-error",
                    explained.text,
                    full,
                ));
            }
            if health.present {
                if health.pid > 0 {
                    card = card.child(value_row("PID", health.pid.to_string()));
                }
                if !health.mode.is_empty() {
                    card = card.child(value_row(t("Mode"), sentence_label(&health.mode)));
                }
                if health.uptime_secs > 0 {
                    card = card.child(value_row(
                        t("Uptime"),
                        human_duration(health.uptime_secs as f64),
                    ));
                }
                if let Some(at) = &health.last_heartbeat {
                    card = card.child(value_row(t("Last heartbeat"), at.clone()));
                }
                if let Some(at) = &health.last_sync_at {
                    card = card.child(value_row(t("Last sync"), at.clone()));
                }
                if let Some(at) = &health.next_schedule_at {
                    card = card.child(value_row(t("Next scheduled run"), at.clone()));
                }
                if !health.active_tasks.is_empty() {
                    card = card.child(value_row(t("Active tasks"), health.active_tasks.join(", ")));
                }
            } else {
                card = card.child(hint(t("The service has not reported in.")));
            }
            body = body.child(card);
        }
    }
    body.into_any_element()
}

// MARK: - History

fn history_region(this: &GnDriveWindow) -> Region {
    if this.simulation == states::Simulation::EmptyHistory {
        return Region::Empty;
    }
    let error = this.history_error.is_some();
    states::feed_region(
        this.history_in_flight(),
        error,
        this.history_loaded,
        this.history.len(),
    )
}

fn history_empty(cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let (title, detail) = states::history_empty_copy();
    states::empty_block(
        title,
        detail,
        tip_button(
            "history-empty-back",
            "back",
            t("Show my flows"),
            t("Go back to your flows so you can run one"),
            Some(t("Esc")),
            Look::Primary,
            cx.listener(|this, _, _, cx| {
                this.panel = Panel::Closed;
                cx.notify();
            }),
        ),
    )
}

fn history_error_block(this: &GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let sentence = this
        .history_error
        .clone()
        .unwrap_or_else(|| t("Could not load run history.").into());
    let code = this.history_error_code.clone().unwrap_or_default();
    states::error_block(
        "history-error",
        sentence,
        states::details_tip(&code, &this.history_error.clone().unwrap_or_default()),
        tip_button(
            "history-retry",
            "refresh",
            t("Retry"),
            t("Load run history again"),
            None,
            Look::Primary,
            cx.listener(|this, _, _, cx| {
                this.history_error = None;
                this.history_error_code = None;
                this.load_settings_tab(cx);
            }),
        ),
    )
}

fn history(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    match history_region(this) {
        Region::Loading => return states::loading_block("history-loading", 6),
        Region::Error => return history_error_block(this, cx),
        Region::Empty => return history_empty(cx),
        Region::Ready => {}
    }

    let mut list = column();
    if this.history_error.is_some() {
        list = list.child(history_error_block(this, cx));
    }
    list = list.child(div().flex().justify_end().child(tip_button(
        "history-clear",
        "trash",
        t("Clear history"),
        t("Delete the list of past runs. Your flows and cloud accounts are kept"),
        None,
        Look::OutlineDanger,
        cx.listener(|this, _, _, cx| {
            this.ask = Some((
                Ask {
                    title: t("Clear history?").into(),
                    message: t("Every recorded run is removed from this list. Your flows and cloud accounts are kept. This cannot be undone.").into(),
                    confirm: t("Clear history").into(),
                    confirm_icon: "trash",
                    destructive: true,
                },
                AskAction::ClearHistory,
            ));
            cx.notify();
        }),
    )));
    // The history list reads the snapshot cache's (id, name) pairs, already
    // in rail order.
    let known = this.flow_cache.history_names.clone();
    let flows: Vec<(&str, &str)> = known
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str()))
        .collect();
    for entry in &this.history {
        let title = crate::format::history_title(&entry.profile_name, &entry.id, &flows);
        let mut meta = Vec::new();
        if !entry.action.is_empty() {
            meta.push(crate::format::action_label(&entry.action).to_string());
        }
        if entry.duration > 0.0 {
            meta.push(human_duration(entry.duration));
        }
        if entry.bytes > 0 {
            meta.push(human_bytes(entry.bytes));
        }
        if entry.files > 0 {
            meta.push(tf("{1} files", &[("1", &entry.files)]));
        }
        let mut row = card()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w(px(0.)).child(crate::text::clip(
                        SharedString::from(format!("history-title-{}", entry.id)),
                        title,
                    )))
                    .child(chip(
                        if entry.state.is_empty() {
                            t("Idle")
                        } else {
                            status_label(&entry.state)
                        },
                        tone_for_status(&entry.state),
                    )),
            )
            .child(crate::text::wrap_muted(crate::format::friendly_time(
                &entry.started_at,
            )));
        if !meta.is_empty() {
            row = row.child(
                crate::text::wrap(meta.join(" · "))
                    .text_xs()
                    .text_color(status_color(&entry.state)),
            );
        }
        if entry.errors > 0 || !entry.error_message.is_empty() {
            let (shown, full) = if entry.error_message.is_empty() {
                let text = tf("{1} errors.", &[("1", &entry.errors)]);
                (text.clone(), text)
            } else {
                let explained = crate::format::explain("", &entry.error_message);
                let full = if explained.text == entry.error_message {
                    explained.text.clone()
                } else {
                    tf(
                        "{1}\nDetails: {2}",
                        &[("1", &explained.text), ("2", &entry.error_message)],
                    )
                };
                (explained.text, full)
            };
            row = row.child(crate::text::wrap_err_tip(
                SharedString::from(format!("history-error-{}", entry.id)),
                shown,
                full,
            ));
        }
        list = list.child(row);
    }
    list.into_any_element()
}

// MARK: - Logs

/// Colours each log line by its level word, the second on the line.
pub(crate) fn log_line_style() -> LineStyle {
    Rc::new(|_, line: &str| {
        let theme = theme();
        let level = line.split_whitespace().nth(1).unwrap_or("");
        let color = if line.starts_with(DETAILS) {
            theme.muted
        } else {
            match level.to_ascii_lowercase().as_str() {
                "error" | "fatal" | "panic" => theme.err,
                "warn" | "warning" => theme.warn,
                "debug" | "trace" => theme.muted,
                _ => return Vec::new(),
            }
        };
        let style = HighlightStyle {
            color: Some(gpui::Hsla::from(color)),
            ..Default::default()
        };
        vec![(0..line.len(), style)]
    })
}

const DETAILS: &str = "    Details: ";

/// What the pane shows: errors in plain words with the raw text under them.
fn log_text(lines: &[crate::engine::LogLine]) -> String {
    let mut out = String::new();
    for line in lines {
        let time = ns_ui::strip_ansi(&line.time);
        let level = line.level.to_ascii_lowercase();
        if !out.is_empty() {
            out.push('\n');
        }
        if matches!(level.as_str(), "error" | "fatal" | "panic") {
            let explained = crate::format::explain("", &line.msg);
            out.push_str(&format!("{time} {} {}", line.level, explained.text)); // i18n:off Layout only.
            if explained.text != line.msg {
                out.push('\n');
                out.push_str(DETAILS);
                out.push_str(&line.msg);
            }
        } else {
            out.push_str(&format!("{time} {:<5} {}", line.level, line.msg)); // i18n:off Layout only.
        }
    }
    out
}

fn logs(
    this: &mut GnDriveWindow,
    window: &mut Window,
    cx: &mut Context<GnDriveWindow>,
) -> AnyElement {
    let theme = theme();
    let mut body = column();
    if let Some(error) = &this.settings_error {
        body = body.child(error_card(error, cx));
    }

    body = body.child(section_label(t("Health checks")));
    match &this.doctor {
        None => {
            if this.settings_error.is_none() {
                body = body.child(working(t("Running checks")));
                body = body.child(states::loading_block("doctor-skeleton", 4));
            }
        }
        Some(report) => {
            body = body.child(div().px_2().child(chip(
                if report.ok {
                    t("All checks passed")
                } else {
                    t("Needs attention")
                },
                if report.ok { Tone::Ok } else { Tone::Warn },
            )));
            if report.checks.is_empty() {
                body = body.child(hint(t("The engine returned no checks.")));
            }
            if !report.data_files.is_empty() {
                body = body.child(section_label(t("Data files")));
                body = body.child(hint(
                    t("These files live in the settings folder. They hold your password setup, history, and connection settings."),
                ));
                for file in &report.data_files {
                    body = body.child(div().px_2().child(crate::text::clip(
                        SharedString::from(format!("data-file-{file}")),
                        file.clone(),
                    )));
                }
            }
            for check in &report.checks {
                let raw_label = if check.label.is_empty() {
                    check.id.clone()
                } else {
                    check.label.clone()
                };
                let label = check_label(&check.id, sentence_label(&raw_label));
                body = body.child(
                    card()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        crate::text::clip(
                                            SharedString::from(format!("doctor-{}", check.id)),
                                            label,
                                        )
                                        .text_sm(),
                                    ),
                                )
                                .child(chip(
                                    status_words(&check.status),
                                    tone_for_status(&check.status),
                                )),
                        )
                        .when(!check.detail.is_empty(), |row| {
                            row.child(crate::text::wrap_muted(check.detail.clone()))
                        }),
                );
            }
        }
    }

    let has_log_text = this
        .logs
        .as_ref()
        .is_some_and(|page| !page.lines.is_empty());
    body = body.child(tip_button(
        "logs-filter",
        "alert",
        if this.log_errors_only {
            t("Showing problems")
        } else {
            t("Showing all lines")
        },
        t("Switch between every log line and warnings plus errors"),
        None,
        Look::Quiet,
        cx.listener(|this, _, _, cx| {
            this.log_errors_only = !this.log_errors_only;
            this.refresh_logs(cx);
        }),
    ));
    let mut header = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_1()
        .child(div().flex_1().min_w_0().child(section_label(t("Log"))));
    header = header.child(tip_icon(
        "logs-refresh",
        "refresh",
        t("Load the newest log lines"),
        None,
        IconTone::Quiet,
        cx.listener(|this, _, _, cx| {
            this.refresh_logs(cx);
            cx.notify();
        }),
    ));
    if has_log_text {
        let entity = cx.entity();
        header = header.child(tip_icon(
            "logs-copy",
            "copy",
            t("Copy the log text to the clipboard so you can paste it into a message"),
            None,
            IconTone::Quiet,
            move |_, _, cx| {
                let text = entity
                    .read(cx)
                    .logs
                    .as_ref()
                    .map(|page| {
                        page.lines
                            .iter()
                            .map(|line| format!("{} {} {}", line.time, line.level, line.msg))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                entity.update(cx, |this, cx| {
                    this.notice(Severity::Success, t("Log copied"), cx);
                });
            },
        ));
    }
    body = body.child(header);

    let log_count = this.logs.as_ref().map(|page| page.lines.len()).unwrap_or(0);
    let log_region = if this.simulation == states::Simulation::EmptyLogs {
        Region::Empty
    } else {
        states::feed_region(
            this.logs_in_flight(),
            this.logs_error.is_some(),
            this.logs.is_some(),
            log_count,
        )
    };
    match log_region {
        Region::Loading => {
            body = body.child(states::loading_block("logs-skeleton", 6));
        }
        Region::Error => {
            let sentence = this
                .logs_error
                .clone()
                .unwrap_or_else(|| t("Could not load the log.").into());
            let code = this.logs_error_code.clone().unwrap_or_default();
            body = body.child(states::error_block(
                "logs-error",
                sentence,
                states::details_tip(&code, &this.logs_error.clone().unwrap_or_default()),
                tip_button(
                    "logs-retry",
                    "refresh",
                    t("Retry"),
                    t("Load the log again"),
                    None,
                    Look::Primary,
                    cx.listener(|this, _, _, cx| {
                        this.logs_error = None;
                        this.logs_error_code = None;
                        this.refresh_logs(cx);
                    }),
                ),
            ));
        }
        Region::Empty => {
            let (title, detail) = states::logs_empty_copy();
            body = body.child(states::empty_block(
                title,
                detail,
                tip_button(
                    "logs-empty-refresh",
                    "refresh",
                    t("Refresh"),
                    t("Check again for new log lines"),
                    None,
                    Look::Primary,
                    cx.listener(|this, _, _, cx| {
                        this.refresh_logs(cx);
                        cx.notify();
                    }),
                ),
            ));
        }
        Region::Ready => {
            let Some(page) = this.logs.clone() else {
                return body.into_any_element();
            };
            if page.dropped > 0 {
                body = body.child(hint(tf(
                    "{1} older lines were dropped.",
                    &[("1", &page.dropped)],
                )));
            }
            let text = log_text(&page.lines);
            if this.log_shown != text {
                this.log_shown = text.clone();
                this.log_view
                    .update(cx, |view, cx| view.set_text(text, window, cx));
            }
            body = body.child(
                div()
                    .w_full()
                    .h(px(360.))
                    .rounded(theme.radius_lg)
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border)
                    .child(this.log_view.clone()),
            );
        }
    }
    body.into_any_element()
}

// MARK: - About

fn about(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    let mut body = column()
        .child(section_label("GN Drive"))
        .child(value_row(t("Version"), this.version()))
        .child(value_row("rclone", this.rclone_version()));
    // An update there replaces an app this window cannot restart.
    if let Some(machine) = &this.machine {
        return body
            .child(hint(tf(
                "Update GN Drive on {machine} itself.",
                &[("machine", machine)],
            )))
            .into_any_element();
    }
    body = body.child(section_label(t("Updates")));

    let available = this
        .update
        .as_ref()
        .map(|update| update.update_available)
        .unwrap_or(false);
    let mut actions = div().flex().flex_wrap().gap_2().px_2();
    if this.update_busy {
        actions = actions.child(tip_button_off(
            "update-check",
            "refresh",
            t("Checking…"),
            t("Looking online for a newer version of GN Drive"),
            None,
            Look::Quiet,
        ));
    } else {
        actions = actions.child(tip_button(
            "update-check",
            "refresh",
            t("Check for updates"),
            t("Look online for a newer version of GN Drive"),
            None,
            Look::Quiet,
            cx.listener(|this, _, _, cx| this.check_update(cx)),
        ));
    }
    if available {
        actions = actions.child(tip_button(
            "update-apply",
            "download",
            t("Apply update"),
            t("Download the new version and install it over this one"),
            None,
            Look::Primary,
            cx.listener(|this, _, _, cx| {
                this.ask = Some((
                    Ask {
                        title: t("Apply update?").into(),
                        message: t("GN Drive downloads the new version and replaces itself. \
                                  Restart it afterwards to finish.")
                        .into(),
                        confirm: t("Apply update").into(),
                        confirm_icon: "download",
                        destructive: false,
                    },
                    AskAction::ApplyUpdate,
                ));
                cx.notify();
            }),
        ));
    }
    body = body.child(actions);

    if this.update_text.is_empty() {
        body = body.child(hint(t("Check to see whether a newer release exists.")));
    } else {
        let mut card = card().child(crate::text::wrap(this.update_text.clone()).text_sm());
        if let Some(update) = &this.update {
            card = card.child(
                div()
                    .flex()
                    .gap_1()
                    .child(chip(
                        if update.update_available {
                            t("Update available")
                        } else {
                            t("Up to date")
                        },
                        if update.update_available {
                            Tone::Accent
                        } else {
                            Tone::Ok
                        },
                    ))
                    .when(!update.latest.is_empty(), |row| {
                        row.child(chip(
                            tf("latest {1}", &[("1", &update.latest)]),
                            Tone::Neutral,
                        ))
                    }),
            );
            if !update.checked_at.is_empty() {
                card = card.child(crate::text::wrap_muted(tf(
                    "Checked {1}",
                    &[("1", &update.checked_at)],
                )));
            }
        }
        if !this.update_url.is_empty() {
            let url = this.update_url.clone();
            let copy = this.update_url.clone();
            card = card.child(
                div()
                    .flex()
                    .gap_2()
                    .child(tip_button(
                        "update-open",
                        "globe",
                        t("Open release"),
                        t("Open the release page in your web browser"),
                        None,
                        Look::Quiet,
                        move |_, _, _| ns_ui::open_url(&url),
                    ))
                    .child(tip_button(
                        "update-copy",
                        "copy",
                        t("Copy link"),
                        t("Copy the download link for this release to the clipboard"),
                        None,
                        Look::Quiet,
                        move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                        },
                    )),
            );
        }
        body = body.child(card);
    }
    body.into_any_element()
}

#[cfg(test)]
mod service_switch_tests {
    #[test]
    fn no_settings_switch_installs_the_service() {
        // The service takes the instance lock, so the window could not open
        // after the next login.
        assert!(!include_str!("settings.rs").contains(concat!("\"startAt", "Login\",")));
        let body = include_str!("main.rs")
            .split("fn set_setting")
            .nth(1)
            .and_then(|rest| rest.split("fn service_action").next())
            .expect("set_setting");
        assert!(!body.contains("service.install"));
    }
}
