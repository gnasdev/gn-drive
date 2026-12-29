//! Modal surfaces on Kit's dialog: the new-flow, add-remote, OAuth,
//! folder-browser, and password dialogs, plus the confirmation. They only
//! render; every action is a `GnDriveWindow` method.
//!
//! The window's state says which dialogs are open. `sync_dialogs` opens and
//! closes Kit's layers to match it.

use crate::i18n::{t, tf};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, SharedString, Window, div, prelude::*, px,
};
use gpui_kit::component::{
    Icon, Sizable as _, WindowExt as _, h_flex,
    input::{MoveDown, MoveUp},
    list::ListItem,
    spinner::Spinner,
};
use ns_ui::Tone;

use crate::format::human_bytes;
use crate::palette::theme;
use crate::states::{self, chip};
use crate::tip::{Look, icon_of, tip_button, tip_button_off, tip_on};
use crate::{GnDriveWindow, Overlay};

/// One Kit dialog layer, bottom first.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Modal {
    NewFlow,
    AddRemote,
    OAuth,
    Browse,
    ChangePassword,
    RemovePassword,
    SetPassword,
    Confirm,
}

/// Title, body and footer buttons of one dialog.
struct Content {
    title: SharedString,
    body: AnyElement,
    actions: Vec<AnyElement>,
}

fn wanted(this: &GnDriveWindow) -> Vec<Modal> {
    let mut want = Vec::new();
    match this.overlay {
        Overlay::None => {}
        Overlay::NewFlow => want.push(Modal::NewFlow),
        Overlay::AddRemote => want.push(Modal::AddRemote),
        Overlay::OAuth => want.push(Modal::OAuth),
        Overlay::Browse(_) => want.push(Modal::Browse),
        Overlay::ChangePassword => want.push(Modal::ChangePassword),
        Overlay::RemovePassword => want.push(Modal::RemovePassword),
        Overlay::SetPassword => want.push(Modal::SetPassword),
    }
    if this.ask.is_some() {
        want.push(Modal::Confirm);
    }
    want
}

/// Make Kit's dialog layers match the window's state.
pub(crate) fn sync_dialogs(
    this: &mut GnDriveWindow,
    window: &mut Window,
    cx: &mut Context<GnDriveWindow>,
) {
    let want = wanted(this);
    if want == this.dialogs_shown {
        return;
    }
    // A dialog added on top keeps the ones under it, and their fields.
    let keeps = want.starts_with(&this.dialogs_shown);
    let from = if keeps { this.dialogs_shown.len() } else { 0 };
    this.dialogs_shown = want.clone();
    let entity = cx.entity();
    window.defer(cx, move |window, cx| {
        if !keeps {
            window.close_all_dialogs(cx);
        }
        for &modal in &want[from..] {
            open(modal, entity.clone(), window, cx);
        }
        // Ready to type: after the dialog has taken the focus for itself.
        if want[from..].contains(&Modal::SetPassword) {
            let input = entity.read(cx).password_input.clone();
            window.defer(cx, move |window, cx| {
                gpui::Focusable::focus_handle(input.read(cx), cx).focus(window, cx);
            });
        }
    });
}

fn open(modal: Modal, entity: Entity<GnDriveWindow>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, window, cx| {
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) - 32.).min(480.);
        let height = (f32::from(viewport.height) - 200.).max(160.);
        let content = entity.update(cx, |this, cx| content(this, modal, cx));
        let Some(content) = content else {
            return dialog;
        };
        let closed = entity.clone();
        let entered = entity.clone();
        dialog
            .title(div().pr_6().child(content.title))
            .w(px(width))
            .child(
                div()
                    .id("dialog-body")
                    .w_full()
                    .min_w_0()
                    .max_h(px(height))
                    .px_4()
                    .overflow_y_scroll()
                    .child(content.body),
            )
            .footer(
                h_flex()
                    .w_full()
                    .px_4()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .children(content.actions),
            )
            // Enter in a field acts on the dialog; the state closes it.
            .on_ok(move |_, _, cx| {
                entered.update(cx, |this, cx| submit(this, modal, cx));
                false
            })
            .on_close(move |_, _, cx| {
                closed.update(cx, |this, cx| {
                    this.dialogs_shown.clear();
                    if modal == Modal::Confirm {
                        this.ask = None;
                        cx.notify();
                    } else {
                        this.close_overlay(cx);
                    }
                });
            })
    });
}

fn submit(this: &mut GnDriveWindow, modal: Modal, cx: &mut Context<GnDriveWindow>) {
    match modal {
        Modal::NewFlow => this.submit_new_flow(cx),
        Modal::Browse => {
            let path = this.browse_input.read(cx).text().to_string();
            this.load_folder(path, cx);
        }
        Modal::SetPassword => this.submit_auth(cx),
        _ => {}
    }
}

fn content(
    this: &mut GnDriveWindow,
    modal: Modal,
    cx: &mut Context<GnDriveWindow>,
) -> Option<Content> {
    Some(match modal {
        Modal::NewFlow => new_flow(this, cx),
        Modal::AddRemote => add_remote(this, cx),
        Modal::OAuth => oauth(this, cx),
        Modal::Browse => browse(this, cx),
        Modal::ChangePassword => change_password(this, cx),
        Modal::RemovePassword => remove_password(this, cx),
        Modal::SetPassword => set_password(this, cx),
        Modal::Confirm => return confirm(this, cx),
    })
}

/// The confirmation. Nothing runs until the user answers; the caller's `Ask`
/// carries all the wording.
fn confirm(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Option<Content> {
    let (ask, _) = this.ask.as_ref()?;
    let glyph = ask.confirm_icon;
    let label = ask.confirm.clone();
    let destructive = ask.destructive;
    let title = match &this.machine {
        // Nothing is confirmed without naming where it happens.
        // i18n:off A name before a translated title.
        Some(machine) => format!("{machine}: {}", ask.title).into(),
        // i18n:on
        None => ask.title.clone(),
    };
    let body = crate::text::wrap(ask.message.clone())
        .text_sm()
        .into_any_element();
    let cancel = tip_button(
        "ask-cancel",
        "back",
        t("Cancel"),
        t("Keep things as they are"),
        Some(t("Esc")),
        Look::Outline,
        cx.listener(|this, _, _, cx| {
            this.ask = None;
            cx.notify();
        }),
    );
    let accept = tip_button(
        "ask-confirm",
        glyph,
        label.clone(),
        label,
        None,
        if destructive {
            Look::Danger
        } else {
            Look::Primary
        },
        cx.listener(|this, _, _, cx| this.confirm_ask(cx)),
    );
    Some(Content {
        title,
        body,
        actions: vec![cancel, accept],
    })
}

// MARK: - Shared pieces

fn column() -> gpui::Div {
    div().w_full().min_w(px(0.)).flex().flex_col().gap_2()
}

/// The column every dialog body starts with: one quiet line under the title.
fn lead(detail: &'static str) -> gpui::Div {
    column().child(crate::text::wrap_muted(detail))
}

fn label(text: &'static str) -> gpui::Div {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme().muted)
        .child(text)
}

fn working(text: &'static str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(Spinner::new().small())
        .child(crate::text::wrap_muted(text))
}

fn note(text: impl Into<SharedString>) -> gpui::Div {
    crate::text::wrap_muted(text).py_2()
}

fn error_line(text: impl Into<SharedString>) -> gpui::Div {
    let theme = theme();
    crate::text::wrap_err(text)
        .px_2()
        .py_1()
        .rounded(theme.radius)
        .bg(theme.err_bg)
}

fn cancel_button(id: &'static str, cx: &mut Context<GnDriveWindow>) -> AnyElement {
    tip_button(
        id,
        "back",
        t("Cancel"),
        t("Close this window without making any changes"),
        Some(t("Esc")),
        Look::Outline,
        cx.listener(|this, _, _, cx| this.close_overlay(cx)),
    )
}

// MARK: - New flow

fn new_flow(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    let body = lead(t("You can rename it later."))
        .child(label(t("Flow name")))
        .child(this.new_flow_input.clone())
        .child(note(
            t("A flow is a set of folders that stay in sync. Pick where files come from and where they go."),
        ));
    let cancel = cancel_button("new-flow-cancel", cx);
    let create = tip_button(
        "new-flow-create",
        "plus",
        t("Create"),
        t("Create the flow and open it so you can add folders"),
        None,
        Look::Primary,
        cx.listener(|this, _, _, cx| this.submit_new_flow(cx)),
    );
    Content {
        title: t("New flow").into(),
        body: body.into_any_element(),
        actions: vec![cancel, create],
    }
}

// MARK: - Add remote

fn add_remote(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    let theme = theme();
    let mut body = lead(t("Name it, then pick the service."))
        .child(label(t("Account name")))
        .child(this.add_name_input.clone())
        .child(note(t(
            "Pick a short name you will recognise, like “nas” or “work-drive”.",
        )))
        .child(label(t("Service")));

    if this.providers.is_empty() && this.providers_error.is_some() {
        let error = this.providers_error.clone().unwrap_or_default();
        let (sentence, code) = states::error_parts(&error);
        body = body.child(states::error_block(
            "add-remote-error",
            sentence,
            states::details_tip(&code, &error),
            tip_button(
                "add-remote-retry",
                "refresh",
                t("Retry"),
                t("Load the cloud services again"),
                None,
                Look::Primary,
                cx.listener(|this, _, _, cx| this.retry_providers(cx)),
            ),
        ));
    } else if this.providers.is_empty() && !this.providers_loaded {
        body = body
            .child(working(t("Loading the list of cloud services…")))
            .child(states::loading_block("add-remote-skeleton", 5));
    } else if this.providers.is_empty() {
        body = body.child(note(t(
            "No cloud services are available right now. Close this window and try again.",
        )));
    } else {
        body = body.child(
            div()
                .w_full()
                // The field would swallow the arrows: they move in the list.
                .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                    this.move_highlight(false, cx);
                    cx.stop_propagation();
                }))
                .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                    this.move_highlight(true, cx);
                    cx.stop_propagation();
                }))
                .child(this.add_search_input.clone()),
        );
        let query = this.add_search_input.read(cx).text().to_string();
        let mut list = div()
            .id("add-remote-providers")
            .track_scroll(&this.add_scroll)
            .w_full()
            .max_h(px(220.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border);
        let mut shown = 0;
        for provider in crate::remotes::listed_providers(&this.providers, &query) {
            let highlighted = this.add_highlight == Some(shown);
            shown += 1;
            let selected = this.add_provider.as_deref() == Some(provider.name.as_str());
            let kind = provider.name.clone();
            let mut row = h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .gap_2()
                .child(
                    div()
                        .w(px(120.))
                        .max_w_full()
                        .min_w(px(0.))
                        .text_sm()
                        .child(
                            crate::text::clip(
                                SharedString::from(format!("provider-name-{}", provider.name)),
                                crate::remotes::provider_label(&provider.name),
                            )
                            .font_weight(gpui::FontWeight::MEDIUM),
                        ),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        crate::text::clip(
                            SharedString::from(format!("provider-desc-{}", provider.name)),
                            provider.description.clone(),
                        )
                        .text_xs()
                        .text_color(theme.muted),
                    ),
                );
            if provider.oauth {
                row = row.child(chip(t("Browser sign-in"), Tone::Accent));
            }
            let tip = tf(
                "Choose {1} for this cloud account. {2}",
                &[
                    ("1", &crate::remotes::provider_label(&provider.name)),
                    ("2", &provider.description),
                ],
            );
            let item = ListItem::new(SharedString::from(format!("provider-{}", provider.name)))
                .selected(selected)
                .role(gpui::Role::Button)
                .accessibility_label(tip.clone())
                .child(row)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.pick_provider(&kind, window, cx);
                }));
            list = list.child(
                tip_on(
                    div().id(SharedString::from(format!(
                        "provider-tip-{}",
                        provider.name
                    ))),
                    tip,
                    None,
                )
                // The row the arrow keys are on; Enter picks it.
                .flex_shrink_0()
                .border_l_2()
                .border_color(if highlighted {
                    theme.accent
                } else {
                    gpui::Rgba::default()
                })
                .when(highlighted, |row| row.bg(theme.hover))
                .child(item),
            );
        }
        if shown == 0 && !query.trim().is_empty() {
            body = body.child(note(t("No service matches that. Try another word.")));
        } else if shown == 0 {
            body = body.child(note(t(
                "No cloud services are available right now. Close this window and try again.",
            )));
        } else {
            body = body.child(list);
        }
    }

    let oauth = this
        .add_provider
        .as_deref()
        .and_then(|kind| this.providers.iter().find(|provider| provider.name == kind))
        .map(|provider| provider.oauth)
        .unwrap_or(false);

    if this.add_provider.is_some() {
        if oauth {
            body = body.child(note(
                t("Next, you will sign in with your account in the browser. GN Drive never sees your password."),
            ));
        } else if this.add_options.is_empty() {
            body = body.child(note(t("Nothing else to fill in for this service.")));
        } else {
            body = body.child(label(t("Settings")));
            if this.add_busy {
                body = body.child(working(t("Saving this cloud account…")));
            }
            if let Some(error) = &this.add_error {
                body = body.child(error_line(error.clone()));
            }
            for option in &this.add_options {
                let Some(input) = this.add_fields.get(&option.name).cloned() else {
                    continue;
                };
                let secret = option.secret();
                let name = option.name.clone();
                let revealed = this.revealed_secrets.contains(&name);
                let kind = this.add_provider.as_deref().unwrap_or_default();
                let plain = crate::remotes::field_label(kind, &name);
                let title = plain.map_or_else(|| name.clone(), str::to_string);
                let caption = if secret {
                    tf("{name} (kept private)", &[("name", &title)])
                } else {
                    title
                };
                let mut row = column()
                    .child(crate::text::wrap_muted(caption))
                    .child(input.clone());
                if plain.is_some() {
                    row = row.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted)
                            .child(tf("rclone name: {name}", &[("name", &name)])),
                    );
                }
                if secret {
                    let field = input.clone();
                    let key = name.clone();
                    row = row.child(tip_button(
                        format!("add-reveal-{name}"),
                        if revealed { "eye-off" } else { "eye" },
                        if revealed { t("Hide") } else { t("Show") },
                        t("Show or hide this secret. It is never written to the log"),
                        None,
                        Look::Quiet,
                        cx.listener(move |this, _, _, cx| {
                            let show = !this.revealed_secrets.contains(&key);
                            if show {
                                this.revealed_secrets.insert(key.clone());
                            } else {
                                this.revealed_secrets.remove(&key);
                            }
                            field.update(cx, |input, cx| input.set_masked(!show, cx));
                            cx.notify();
                        }),
                    ));
                }
                body = body.child(row);
            }
        }
    }

    let cancel = cancel_button("add-remote-cancel", cx);
    let saving = this.add_busy || this.oauth_busy;
    let submit = if saving {
        tip_button_off(
            "add-remote-submit",
            if oauth { "globe" } else { "plus" },
            states::busy_label(true, t("Saving…"), t("Add")),
            t("Wait for this cloud account to finish saving"),
            None,
            Look::Primary,
        )
    } else {
        tip_button(
            "add-remote-submit",
            if oauth { "globe" } else { "plus" },
            if oauth { t("Sign in") } else { t("Add") },
            if oauth {
                t("Open your browser to sign in and connect this cloud account")
            } else {
                t("Save this cloud account so your flows can use it")
            },
            None,
            Look::Primary,
            cx.listener(|this, _, _, cx| this.submit_add_remote(cx)),
        )
    };
    Content {
        title: t("Add cloud account").into(),
        body: body.into_any_element(),
        actions: vec![cancel, submit],
    }
}

// MARK: - OAuth

fn oauth(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    let theme = theme();
    let status = if this.oauth_status.is_empty() {
        "starting".to_string()
    } else {
        this.oauth_status.clone()
    };
    let tone = match status.as_str() {
        "authorized" => Tone::Ok,
        "failed" | "error" | "expired" | "cancelled" => Tone::Warn,
        _ => Tone::Accent,
    };
    let mut body = lead(t("Finish in your browser."))
        .child(label(t("Sign-in progress")))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(chip(status, tone)),
        );
    if this.oauth_url.is_empty() {
        body = body
            .child(working(t("Preparing the sign-in link…")))
            .child(states::loading_block("oauth-skeleton", 2));
    } else {
        body = body
            .child(note(
                t("Open the link, sign in with your account in the browser, and approve access. GN Drive never sees your password. This window updates when you are done."),
            ))
            .child(
                tip_on(div().id("oauth-url"), this.oauth_url.clone(), None)
                    .w_full()
                    .min_w_0()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .child(
                        crate::text::wrap(this.oauth_url.clone())
                            .text_xs()
                            .text_color(theme.muted),
                    ),
            );
    }

    let mut actions = vec![cancel_button("oauth-cancel", cx)];
    if !this.oauth_url.is_empty() {
        actions.push(tip_button(
            "oauth-copy",
            "copy",
            t("Copy link"),
            t("Copy the sign-in link to the clipboard"),
            None,
            Look::Outline,
            cx.listener(|this, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(this.oauth_url.clone()));
            }),
        ));
        actions.push(tip_button(
            "oauth-open",
            "globe",
            t("Open in browser"),
            t("Open the sign-in page in your web browser"),
            None,
            Look::Primary,
            cx.listener(|this, _, _, cx| {
                if !this.oauth_url.is_empty() {
                    cx.open_url(&this.oauth_url);
                }
            }),
        ));
    }
    if this.is_mock() {
        actions.push(tip_button(
            "oauth-mock",
            "check",
            t("Complete (mock)"),
            t("Pretend the sign-in finished (demo mode only)"),
            None,
            Look::Outline,
            cx.listener(|this, _, _, cx| this.complete_oauth_mock(cx)),
        ));
    }
    Content {
        title: t("Sign in to your cloud account").into(),
        body: body.into_any_element(),
        actions,
    }
}

// MARK: - Folder browser

fn browse(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    let theme = theme();
    let up_target = this.browse_parent();
    let up = tip_button(
        "browse-up",
        "back",
        t("Up"),
        t("Go to the parent folder"),
        None,
        Look::Outline,
        cx.listener(move |this, _, _, cx| this.load_folder(up_target.clone(), cx)),
    );
    let go = tip_button(
        "browse-go",
        "folder",
        t("Go"),
        t("Open the folder path typed in the box"),
        Some("↵"),
        Look::Outline,
        cx.listener(|this, _, _, cx| {
            let path = this.browse_input.read(cx).text().to_string();
            this.load_folder(path, cx);
        }),
    );
    let bar = div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(up)
        .child(div().flex_1().min_w_0().child(this.browse_input.clone()))
        .child(go);

    let mut list = div()
        .id("browse-list")
        .w_full()
        .h(px(260.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border);
    if this.browse_loading {
        list = list.child(working(t("Opening folder…")).p_2()).child(
            div()
                .px_2()
                .child(states::loading_block("browse-skeleton", 6)),
        );
    } else if let Some(error) = this.browse_error.clone() {
        let (sentence, code) = states::error_parts(&error);
        let path = this.browse_path.clone();
        list = list.child(div().p_2().child(states::error_block(
            "browse-error",
            sentence,
            states::details_tip(&code, &error),
            tip_button(
                "browse-retry",
                "refresh",
                t("Retry"),
                t("Open this folder again"),
                None,
                Look::Primary,
                cx.listener(move |this, _, _, cx| this.load_folder(path.clone(), cx)),
            ),
        )));
    } else if this.browse_entries.is_empty() {
        list = list.child(note(t(
            "This folder is empty. Press “Choose this folder” to use it, or go up to pick another.",
        )));
    } else {
        for (index, entry) in this.browse_entries.iter().enumerate() {
            let label = if entry.name.is_empty() {
                entry.path.clone()
            } else {
                entry.name.clone()
            };
            let label_text = label.clone();
            let kind = if entry.is_dir { "folder" } else { "file" };
            let row = h_flex()
                .w_full()
                .min_w_0()
                .gap_2()
                .child(Icon::new(icon_of(kind)).small())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(crate::text::clip(("browse-name", index), label.clone()).text_sm()),
                );
            if entry.is_dir {
                let target = this.browse_dir(entry);
                let item = ListItem::new(("browse-entry", index))
                    .role(gpui::Role::Button)
                    .accessibility_label(label_text.clone())
                    .child(row)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load_folder(target.clone(), cx);
                    }));
                list = list.child(
                    tip_on(
                        div().id(("browse-tip", index)),
                        tf(
                            "Open the folder “{label_text}”",
                            &[("label_text", &label_text)],
                        ),
                        None,
                    )
                    .child(item),
                );
            } else {
                list = list.child(
                    row.px_3().py_1().text_color(theme.muted).child(
                        div()
                            .flex_none()
                            .text_xs()
                            .child(human_bytes(entry.size.max(0) as u64)),
                    ),
                );
            }
        }
    }

    let body = lead(t("Open a folder, then choose it."))
        .child(note(
            t("Click a folder to open it, then press “Choose this folder”. You can also type a path, or cloud-account:folder."),
        ))
        .child(bar)
        .child(list);
    let cancel = cancel_button("browse-cancel", cx);
    let apply = tip_button(
        "browse-apply",
        "check",
        t("Choose this folder"),
        t("Use the folder shown above as the location"),
        None,
        Look::Primary,
        cx.listener(|this, _, _, cx| this.apply_browse(cx)),
    );
    Content {
        title: t("Choose a folder").into(),
        body: body.into_any_element(),
        actions: vec![cancel, apply],
    }
}

// MARK: - Passwords

fn set_password(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    // One show button under both fields, so Tab goes from one to the other.
    let masked = this.password_input.read(cx).is_masked();
    let show = tip_button(
        "set-password-reveal",
        if masked { "eye" } else { "eye-off" },
        if masked {
            t("Show password")
        } else {
            t("Hide password")
        },
        if masked {
            t("Show password")
        } else {
            t("Hide password")
        },
        None,
        Look::Quiet,
        cx.listener(move |this, _, _, cx| {
            for input in [&this.password_input, &this.confirm_input] {
                input.update(cx, |input, cx| input.set_masked(!masked, cx));
            }
            cx.notify();
        }),
    );
    let mut body = lead(t(
        "GN Drive encrypts your cloud accounts and run history with it when it locks or quits.",
    ))
    .child(note(t(
        "A forgotten password cannot be recovered. Without it you cannot open your cloud accounts, flows or history again.",
    )))
    .child(label(t("Password")))
    .child(this.password_input.clone())
    .child(label(t("Repeat password")))
    .child(this.confirm_input.clone())
    .child(div().flex().child(show))
    .child(crate::text::wrap_muted(t(
        "GN Drive asks for it after you lock it. Until then your Mac's keychain keeps it open across restarts.",
    )));
    if this.auth_busy {
        body = body.child(working(t("Saving…")));
    }
    if let Some(error) = this.auth_error.clone() {
        body = body.child(error_line(error));
    }
    let cancel = cancel_button("pw-set-cancel", cx);
    let submit = tip_button(
        "pw-set-submit",
        "check",
        t("Set password"),
        t("Protect GN Drive with this password"),
        Some("↵"),
        Look::Primary,
        cx.listener(|this, _, _, cx| this.submit_auth(cx)),
    );
    Content {
        title: t("Set password").into(),
        body: body.into_any_element(),
        actions: vec![cancel, submit],
    }
}

fn change_password(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    let mut body = lead(t("Enter the current password, then a new one."))
        .child(label(t("Current password")))
        .child(this.old_password_input.clone())
        .child(label(t("New password")))
        .child(this.new_password_input.clone());
    if this.auth_busy {
        body = body.child(working(t("Changing password…")));
    }
    if let Some(error) = this.password_error.clone() {
        body = body.child(error_line(error));
    }
    let cancel = cancel_button("pw-change-cancel", cx);
    let submit = tip_button(
        "pw-change-submit",
        "check",
        t("Change password"),
        t("Replace the current password with the new one"),
        None,
        Look::Primary,
        cx.listener(|this, _, _, cx| this.submit_change_password(cx)),
    );
    Content {
        title: t("Change password").into(),
        body: body.into_any_element(),
        actions: vec![cancel, submit],
    }
}

fn remove_password(this: &mut GnDriveWindow, cx: &mut Context<GnDriveWindow>) -> Content {
    let mut body = lead(t("Anyone using this Mac can open it."))
        .child(note(
            t("GN Drive will stop asking for a password when it starts, so anyone using this computer can open it. You can set a new password later in Settings."),
        ))
        .child(label(t("Current password")))
        .child(this.remove_password_input.clone());
    if this.auth_busy {
        body = body.child(working(t("Removing password…")));
    }
    if let Some(error) = this.password_error.clone() {
        body = body.child(error_line(error));
    }
    let cancel = cancel_button("pw-remove-cancel", cx);
    let submit = tip_button(
        "pw-remove-submit",
        "trash",
        t("Remove password"),
        t("Stop asking for a password when GN Drive starts"),
        None,
        Look::Danger,
        cx.listener(|this, _, _, cx| this.submit_remove_password(cx)),
    );
    Content {
        title: t("Remove password").into(),
        body: body.into_any_element(),
        actions: vec![cancel, submit],
    }
}
