//! The colours of the active Kit theme, under the names this window uses.
//!
//! Nothing here is a colour of its own. `refresh` copies what `ns-ui` loaded
//! into Kit at the start of each frame, so a theme change needs no edit here.

use std::cell::Cell;

use gpui::{App, Pixels, Rgba, px};
use gpui_kit::component::ActiveTheme as _;

#[derive(Clone, Copy, Default)]
pub(crate) struct Palette {
    /// The page behind cards and editors.
    pub background: Rgba,
    pub editor: Rgba,
    /// The sidebar, the rail and other side columns.
    pub panel: Rgba,
    /// A raised surface: cards, popovers, node faces.
    pub card: Rgba,
    /// A quiet fill inside a card.
    pub raised: Rgba,
    pub hover: Rgba,
    pub selected: Rgba,
    /// `selected` over a card, for surfaces that must hide what is under them.
    pub selected_solid: Rgba,
    pub border: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub accent: Rgba,
    pub accent_hover: Rgba,
    /// Accent-coloured text and icons. `accent` is for fills and lines.
    pub link: Rgba,
    pub ok: Rgba,
    pub err: Rgba,
    pub err_bg: Rgba,
    pub warn: Rgba,
    pub warn_bg: Rgba,
    pub info: Rgba,
    pub radius: Pixels,
    pub radius_lg: Pixels,
}

thread_local! {
    static CURRENT: Cell<Palette> = Cell::new(Palette {
        radius: px(6.),
        radius_lg: px(8.),
        ..Palette::default()
    });
}

/// Copy the active theme. Call once before building a frame.
pub(crate) fn refresh(cx: &App) {
    let theme = cx.theme();
    let tint = |color: gpui::Hsla| Rgba::from(color.opacity(0.12));
    CURRENT.set(Palette {
        background: theme.background.into(),
        editor: theme.background.into(),
        panel: theme.sidebar.into(),
        card: theme.popover.into(),
        raised: theme.muted.into(),
        hover: theme.list_hover.into(),
        selected: theme.list_active.into(),
        selected_solid: theme.popover.blend(theme.list_active).into(),
        border: theme.border.into(),
        text: theme.foreground.into(),
        muted: theme.muted_foreground.into(),
        accent: theme.primary.into(),
        accent_hover: theme.primary_hover.into(),
        link: theme.link.into(),
        ok: theme.success.into(),
        err: theme.danger.into(),
        err_bg: tint(theme.danger),
        warn: theme.warning.into(),
        warn_bg: tint(theme.warning),
        info: theme.info.into(),
        radius: theme.radius,
        radius_lg: theme.radius_lg,
    });
}

pub(crate) fn theme() -> Palette {
    CURRENT.get()
}
