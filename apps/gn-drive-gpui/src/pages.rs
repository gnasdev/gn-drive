//! Cloud accounts and Settings, drawn as pages in the editor.
//!
//! A 44px band (title and one sentence) over a centered column. The column
//! scrolls; the band and the pinned controls stay put. On a narrow window the
//! band starts with a back arrow, which returns to the flow list.

use crate::i18n::t;
use gpui::{AnyElement, Context, IntoElement, Window, div, prelude::*, px};

use gpui_kit::component::scroll::ScrollableElement as _;

use crate::palette::theme;
use crate::{GnDriveWindow, Panel};

const PAGE_W: f32 = 760.;

pub(crate) fn open_page(
    this: &mut GnDriveWindow,
    window: &mut Window,
    cx: &mut Context<GnDriveWindow>,
) -> Option<AnyElement> {
    let (title, description, pinned, body) = match this.panel {
        Panel::Closed => return None,
        Panel::Remotes => (
            t("Cloud accounts"),
            t("Accounts your flows can sync with, such as Google Drive or a NAS."),
            crate::remotes::pin_add(this).then(|| crate::remotes::pinned(cx)),
            crate::remotes::body(this, cx),
        ),
        Panel::Settings => (
            t("Settings"),
            t("Preferences, the background service, past runs, and logs."),
            Some(crate::settings::tabs(this, cx)),
            crate::settings::body(this, window, cx),
        ),
    };
    Some(shell(
        crate::compact_back(cx),
        title,
        description,
        pinned,
        body,
        #[cfg(feature = "devtools")]
        &this.perf_list_scroll,
    ))
}

fn shell(
    back: Option<AnyElement>,
    title: &'static str,
    description: &'static str,
    pinned: Option<AnyElement>,
    body: AnyElement,
    #[cfg(feature = "devtools")] perf_scroll: &gpui::ScrollHandle,
) -> AnyElement {
    let theme = theme();
    let mut column = div()
        .w_full()
        .max_w(px(PAGE_W))
        .h_full()
        .min_w(px(0.))
        .min_h(px(0.))
        .flex()
        .flex_col();
    if let Some(pinned) = pinned {
        column = column.child(
            div()
                .w_full()
                .min_w(px(0.))
                .flex_shrink_0()
                .pt_3()
                .child(pinned),
        );
    }
    // `ns-ui` owns the handle the dev channel's `scroll` command moves.
    let handle = ns_ui::body_scroll();
    #[cfg(feature = "devtools")]
    let handle = if crate::perf::running() {
        perf_scroll.clone()
    } else {
        handle
    };
    column = column.child(
        div()
            .relative()
            .w_full()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .child(
                div()
                    .id("page-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&handle)
                    .child(div().w_full().min_w(px(0.)).py_3().child(body)),
            )
            .vertical_scrollbar(&handle),
    );

    div()
        .size_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(theme.editor)
        .child(
            div()
                .h(px(44.))
                .flex_shrink_0()
                .px_4()
                .flex()
                .items_center()
                .gap_3()
                .border_b_1()
                .border_color(theme.border)
                .children(back)
                .child(
                    div()
                        .flex_shrink_0()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        crate::text::clip(format!("page-desc-{title}"), description)
                            .text_xs()
                            .text_color(theme.muted),
                    ),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .min_w(px(0.))
                .w_full()
                .flex()
                .justify_center()
                .px_4()
                .child(column),
        )
        .into_any_element()
}
