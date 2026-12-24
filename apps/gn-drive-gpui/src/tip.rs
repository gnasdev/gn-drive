//! Every clickable control in this window goes through here, so every one has
//! a tooltip that says what it does and, when there is one, its shortcut.
//!
//! The `every_control_has_a_tooltip` test scans the sources and fails when a
//! file outside this one builds a button, switch, select, or segmented control
//! directly, or attaches `.on_click(` to an element that has no tooltip.

use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    Disableable as _, Icon, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    menu::{DropdownMenu as _, PopupMenuItem},
    switch::Switch,
    tab::{Tab, TabBar},
    tooltip::Tooltip,
};
use ns_ui::{IconTone, SelectOption};
use std::rc::Rc;

/// How a labelled button reads. One primary action per screen; the rest are
/// quiet, and anything that deletes is `Danger`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Look {
    Primary,
    Quiet,
    Outline,
    /// Filled red. Only a confirmation uses this.
    Danger,
    /// Bordered, with danger-colored text. The press still asks before it deletes.
    OutlineDanger,
    /// Only danger-colored words, for a removal that sits in a card or a panel.
    QuietDanger,
}

/// The Kit (Lucide) icon for a glyph name.
pub(crate) fn icon_of(glyph: &str) -> IconName {
    match glyph {
        "arrow-down-to-line" => IconName::ArrowDownToLine,
        "back" => IconName::ArrowLeft,
        "alert" => IconName::TriangleAlert,
        "check" => IconName::Check,
        "settings" => IconName::Settings,
        "copy" => IconName::Copy,
        "download" => IconName::Download,
        "eye" => IconName::Eye,
        "eye-off" => IconName::EyeOff,
        "file" => IconName::File,
        "folder" => IconName::Folder,
        "globe" => IconName::Globe,
        "history" => IconName::RotateCcwClock,
        "lock" => IconName::Lock,
        "lock-open" => IconName::LockOpen,
        "minus" => IconName::Minus,
        "play" => IconName::Play,
        "plug" => IconName::Zap,
        "plus" => IconName::Plus,
        "refresh" => IconName::RefreshCw,
        "restart" => IconName::RotateCcw,
        "reveal" => IconName::FolderOpen,
        "scope" => IconName::Crosshair,
        "search" => IconName::Search,
        "server" => IconName::Server,
        "stop" => IconName::Square,
        "sync" => IconName::Repeat,
        "terminal" => IconName::Terminal,
        "trash" => IconName::Trash,
        "user" => IconName::User,
        _ => IconName::Circle,
    }
}

/// `Run now` plus `⌘R` reads "Run now  ⌘R" in the tooltip.
fn tip_text(text: impl Into<SharedString>, shortcut: Option<&str>) -> SharedString {
    let text = text.into();
    match shortcut {
        Some(keys) => format!("{text}  {keys}").into(), // i18n:off Layout only.
        None => text,
    }
}

/// A tooltip on any element that already has an id.
pub(crate) fn tip_on<E: StatefulInteractiveElement>(
    element: E,
    text: impl Into<SharedString>,
    shortcut: Option<&str>,
) -> E {
    let text = tip_text(text, shortcut);
    element.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
}

/// Wraps any element in a hover target with a tooltip.
pub(crate) fn with_tip(
    id: impl Into<ElementId>,
    child: impl IntoElement,
    text: impl Into<SharedString>,
    shortcut: Option<&str>,
) -> AnyElement {
    tip_on(div().id((id.into(), "tip")), text, shortcut)
        .child(child)
        .into_any_element()
}

fn styled(button: Button, look: Look) -> Button {
    match look {
        Look::Primary => button.primary(),
        Look::Quiet => button.ghost(),
        Look::Outline => button.outline(),
        Look::Danger => button.danger(),
        Look::OutlineDanger => button.danger().outline(),
        Look::QuietDanger => match crate::palette::quiet_danger() {
            Some(variant) => button.custom(variant),
            None => button.ghost(),
        },
    }
}

fn labeled(id: ElementId, glyph: &str, label: SharedString, look: Look) -> Button {
    styled(
        Button::new(id).small().icon(icon_of(glyph)).label(label),
        look,
    )
}

/// A labelled button with a tooltip.
pub(crate) fn tip_button(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    shortcut: Option<&str>,
    look: Look,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    labeled(id.into(), glyph, label.into(), look)
        .tooltip(tip_text(tooltip, shortcut))
        .on_click(on_click)
        .into_any_element()
}

/// A labelled button that is off, with the tooltip that says why. The tooltip
/// sits on a wrapper so a hover still explains the lock.
pub(crate) fn tip_button_off(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    shortcut: Option<&str>,
    look: Look,
) -> AnyElement {
    let id = id.into();
    let button = labeled(id.clone(), glyph, label.into(), look).disabled(true);
    with_tip(id, button, tooltip, shortcut)
}

/// The same labelled button, stretched to the row. Used when the card is narrow
/// so the primary action is the whole width, not a chip beside helper text.
#[allow(dead_code)]
pub(crate) fn tip_button_wide(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    shortcut: Option<&str>,
    look: Look,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    labeled(id.into(), glyph, label.into(), look)
        .w_full()
        .tooltip(tip_text(tooltip, shortcut))
        .on_click(on_click)
        .into_any_element()
}

/// [`tip_button_off`] at full width.
#[allow(dead_code)]
pub(crate) fn tip_button_off_wide(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    shortcut: Option<&str>,
    look: Look,
) -> AnyElement {
    let id = id.into();
    let button = labeled(id.clone(), glyph, label.into(), look)
        .w_full()
        .disabled(true);
    tip_on(div().id((id, "tip")).w_full(), tooltip, shortcut)
        .child(button)
        .into_any_element()
}

/// An icon button that does not take a press. A hover says why it is off.
#[allow(dead_code)]
pub(crate) fn tip_icon_off(
    id: impl Into<ElementId>,
    glyph: &'static str,
    tooltip: impl Into<SharedString>,
) -> AnyElement {
    let id = id.into();
    let button = Button::new(id.clone())
        .small()
        .ghost()
        .icon(icon_of(glyph))
        .disabled(true);
    with_tip(id, button, tooltip, None)
}

fn icon_button(
    id: ElementId,
    glyph: &str,
    title: SharedString,
    tone: IconTone,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    let button = Button::new(id).icon(icon_of(glyph));
    let button = match tone {
        IconTone::Quiet => button.ghost(),
        IconTone::Accent => button.primary(),
        IconTone::Danger => button.ghost().danger(),
        IconTone::Warn => button.ghost().warning(),
    };
    button.tooltip(title).on_click(on_click)
}

/// An icon-only button; the shortcut rides in the tooltip text.
pub(crate) fn tip_icon(
    id: impl Into<ElementId>,
    glyph: &'static str,
    tooltip: impl Into<SharedString>,
    shortcut: Option<&str>,
    tone: IconTone,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let title = tip_text(tooltip, shortcut);
    icon_button(id.into(), glyph, title, tone, on_click)
        .xsmall()
        .into_any_element()
}

/// The medium icon button used for primary sidebar actions.
#[allow(dead_code)]
pub(crate) fn tip_icon_md(
    id: impl Into<ElementId>,
    glyph: &'static str,
    tooltip: impl Into<SharedString>,
    shortcut: Option<&str>,
    tone: IconTone,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let title = tip_text(tooltip, shortcut);
    icon_button(id.into(), glyph, title, tone, on_click)
        .small()
        .into_any_element()
}

/// A tab that shows its icon and its words. Kit's own `icon` drops the label.
pub(crate) fn tab(glyph: &str, label: &'static str) -> Tab {
    let tab = Tab::new().aria_label(label);
    if glyph.is_empty() {
        return tab.label(label);
    }
    tab.child(
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(Icon::new(icon_of(glyph)).small())
            .child(label),
    )
}

/// A named sidebar destination: icon, label, count, and shortcut.
#[allow(clippy::too_many_arguments)]
pub(crate) fn tip_nav(
    id: impl Into<ElementId>,
    glyph: &'static str,
    label: &'static str,
    count: Option<AnyElement>,
    shortcut: &'static str,
    tooltip: &'static str,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Button::new(id.into())
        .ghost()
        .w_full()
        .selected(active)
        .icon(icon_of(glyph))
        .label(label)
        .child(div().flex_1())
        .children(count)
        .child(div().text_xs().opacity(0.6).child(shortcut))
        .tooltip(tip_text(tooltip, Some(shortcut)))
        .on_click(on_click)
        .into_any_element()
}

/// One icon on the page rail, lit while its page is open.
pub(crate) fn tip_rail(
    id: impl Into<ElementId>,
    glyph: &'static str,
    tooltip: String,
    active: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Button::new(id.into())
        .ghost()
        .icon(icon_of(glyph))
        .selected(active)
        .tooltip(tooltip)
        .on_click(on_click)
        .into_any_element()
}

/// The header that opens and closes one inspector section.
pub(crate) fn tip_section(
    id: impl Into<ElementId>,
    open: bool,
    title: &'static str,
    tooltip: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Button::new(id.into())
        .ghost()
        .xsmall()
        .w_full()
        .icon(if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
        .label(title)
        .child(div().flex_1())
        .tooltip(tooltip.into())
        .on_click(on_click)
        .into_any_element()
}

/// A switch whose tooltip says what turning it on does.
pub(crate) fn tip_switch(
    id: impl Into<ElementId>,
    on: bool,
    disabled: bool,
    tooltip: impl Into<SharedString>,
    on_change: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    let switch = Switch::new(id.clone())
        .checked(on)
        .disabled(disabled)
        .on_change(move |on, window, cx| on_change(*on, window, cx));
    with_tip(id, switch, tooltip, None)
}

/// A drop-down with a tooltip on the whole control.
pub(crate) fn tip_select(
    id: impl Into<ElementId>,
    options: Vec<SelectOption>,
    selected: Option<&str>,
    placeholder: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    disabled: bool,
    on_change: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let selected: Option<SharedString> = selected.map(|value| value.to_string().into());
    let label = options
        .iter()
        .find(|option| Some(&option.value) == selected.as_ref())
        .map(|option| option.label.clone())
        .unwrap_or_else(|| placeholder.into());
    let on_change = Rc::new(on_change);
    Button::new(id.into())
        .small()
        .outline()
        .w_full()
        .label(label)
        .dropdown_caret(true)
        .disabled(disabled)
        .tooltip(tooltip.into())
        .dropdown_menu(move |mut menu, _, _| {
            for option in &options {
                let (value, on_change) = (option.value.clone(), on_change.clone());
                menu = menu.item(
                    PopupMenuItem::new(option.label.clone())
                        .checked(Some(&option.value) == selected.as_ref())
                        .on_click(move |_, window, cx| on_change(&value, window, cx)),
                );
            }
            menu.scrollable(true).max_h(gpui::px(280.))
        })
        .into_any_element()
}

/// A segmented control with a tooltip on the whole strip.
pub(crate) fn tip_segmented(
    id: impl Into<ElementId>,
    segments: impl IntoIterator<Item = (&'static str, &'static str, &'static str)>,
    selected: &str,
    tooltip: impl Into<SharedString>,
    disabled: bool,
    on_change: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = id.into();
    let segments: Vec<_> = segments.into_iter().collect();
    let at = segments.iter().position(|(value, ..)| *value == selected);
    let tabs: Vec<Tab> = segments
        .iter()
        .map(|(_, label, glyph)| tab(glyph, label).disabled(disabled))
        .collect();
    let mut bar = TabBar::new(id.clone())
        .segmented()
        .small()
        .children(tabs)
        .on_click(move |index, window, cx| {
            if let Some((value, ..)) = segments.get(*index)
                && !disabled
            {
                on_change(&SharedString::from(*value), window, cx);
            }
        });
    if let Some(at) = at {
        bar = bar.selected_index(at);
    }
    with_tip(id, bar, tooltip, None)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    /// Constructors that draw a clickable control. Outside this file they must
    /// not be called by name; the `tip_*` wrappers are the only way in.
    const DIRECT: &[&str] = &[
        "Button::new(",
        "IconButton::new(",
        "Switch::new(",
        "button(",
        "quiet_button(",
        "danger_button(",
        "outline_button(",
        "warn_button(",
        "icon_button(",
        "icon_button_md(",
        "rail_button(",
        "select(",
        "segmented(",
    ];

    fn is_ident(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// Whether `line` calls `name` as a free function or associated function,
    /// not as part of a longer identifier such as `tip_button(`.
    fn calls(line: &str, name: &str) -> bool {
        let mut from = 0;
        while let Some(at) = line[from..].find(name) {
            let start = from + at;
            let before = line[..start].chars().next_back();
            let declared = line[..start].trim_end().ends_with("fn");
            let qualified = line[..start].ends_with("ns_ui::");
            let free = !before.is_some_and(|c| is_ident(c) || c == '.' || c == ':');
            if (free || qualified) && !declared {
                return true;
            }
            from = start + name.len();
        }
        false
    }

    fn sources() -> Vec<(String, Vec<String>)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "rs") {
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let text = fs::read_to_string(&path).unwrap();
                // Unit tests may name these in strings; production code may not.
                let body = text.split("#[cfg(test)]").next().unwrap_or("");
                let lines = body
                    .lines()
                    .map(|line| line.split("//").next().unwrap_or("").to_string())
                    .collect();
                out.push((name, lines));
            }
        }
        out
    }

    #[test]
    fn every_control_has_a_tooltip() {
        let mut problems = Vec::new();
        for (file, lines) in sources() {
            if file == "tip.rs" {
                continue;
            }
            for (index, line) in lines.iter().enumerate() {
                for name in DIRECT {
                    if calls(line, name) {
                        problems.push(format!(
                            "{file}:{}: `{}` bypasses the tip_* helpers (no tooltip)",
                            index + 1,
                            name.trim_end_matches('(')
                        ));
                    }
                }
                if line.contains(".on_click(") {
                    let from = index.saturating_sub(14);
                    let to = (index + 6).min(lines.len());
                    let near = lines[from..to].join("\n");
                    let tipped = near.contains(".tooltip(")
                        || near.contains("tip_on(")
                        || near.contains("with_tip(")
                        || near.contains(".tip(")
                        // A menu row is its own words; Kit menus take no tooltip.
                        || near.contains("PopupMenuItem::new(");
                    if !tipped {
                        problems.push(format!(
                            "{file}:{}: `.on_click(` on an element with no tooltip nearby",
                            index + 1
                        ));
                    }
                }
            }
        }
        assert!(
            problems.is_empty(),
            "controls without a tooltip:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn the_scanner_flags_a_bare_button_and_accepts_the_wrappers() {
        assert!(calls(
            "    .child(button(\"id\", \"x\", \"Go\", f))",
            "button("
        ));
        assert!(!calls("    .child(tip_button(\"id\"))", "button("));
        assert!(!calls("fn button(", "button("));
        assert!(calls("ns_ui::icon_button(", "icon_button("));
    }
}
