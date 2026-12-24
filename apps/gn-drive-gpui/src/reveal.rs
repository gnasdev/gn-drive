//! Keeps the focused inspector field on screen. Tab moves focus without
//! scrolling, so a field below the fold would be typed into unseen.

use gpui::{
    AnyElement, App, IntoElement, RenderOnce, ScrollHandle, SharedString, Window, canvas, div,
    point, prelude::*, px,
};

/// The inspector's scroll position, shared with every field in it.
pub(crate) struct InspectorScroll(pub ScrollHandle);

impl gpui::Global for InspectorScroll {}

/// Room left above and below the field once it is brought into view.
const MARGIN: f32 = 12.;

/// How far the content must move down (negative: up) so the field shows. A
/// field taller than the view keeps its top.
pub(crate) fn reveal_delta(field: (f32, f32), view: (f32, f32)) -> f32 {
    let (top, bottom) = (field.0 - MARGIN, field.1 + MARGIN);
    if top < view.0 {
        view.0 - top
    } else if bottom > view.1 {
        -(bottom - view.1).min(top - view.0)
    } else {
        0.
    }
}

/// A field that scrolls the inspector to itself when focus enters it.
#[derive(IntoElement)]
pub(crate) struct Reveal {
    id: SharedString,
    child: AnyElement,
}

impl Reveal {
    pub(crate) fn new(id: impl Into<SharedString>, child: AnyElement) -> Self {
        Self {
            id: id.into(),
            child,
        }
    }
}

impl RenderOnce for Reveal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = window
            .use_keyed_state(
                SharedString::from(format!("{}-reveal", self.id)),
                cx,
                |_, cx| cx.focus_handle(),
            )
            .read(cx)
            .clone();
        let had_focus = window.use_keyed_state(
            SharedString::from(format!("{}-focus", self.id)),
            cx,
            |_, _| false,
        );
        let watched = handle.clone();
        div()
            .track_focus(&handle)
            .relative()
            .w_full()
            .child(self.child)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let inside = watched.contains_focused(window, cx);
                        // Only when focus arrives: scrolling away stays possible.
                        if inside && !*had_focus.read(cx) && cx.has_global::<InspectorScroll>() {
                            let scroll = cx.global::<InspectorScroll>().0.clone();
                            let view = scroll.bounds();
                            let delta = reveal_delta(
                                (f32::from(bounds.top()), f32::from(bounds.bottom())),
                                (f32::from(view.top()), f32::from(view.bottom())),
                            );
                            if delta != 0. {
                                window.on_next_frame(move |window, _| {
                                    let at = scroll.offset();
                                    scroll.set_offset(point(at.x, at.y + px(delta)));
                                    window.refresh();
                                });
                            }
                        }
                        had_focus.update(cx, |had, _| *had = inside);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::reveal_delta;

    #[test]
    fn a_focused_field_is_brought_into_view() {
        let view = (100., 500.);
        // Already visible.
        assert_eq!(reveal_delta((200., 240.), view), 0.);
        // Below the fold: move content up until its bottom shows.
        assert_eq!(reveal_delta((600., 640.), view), -152.);
        // Above: move content down.
        assert_eq!(reveal_delta((20., 60.), view), 92.);
        // Taller than the view: its top stays in sight.
        assert_eq!(reveal_delta((300., 900.), view), -188.);
    }
}

#[cfg(test)]
mod tab_order_tests {
    /// Flow rows and canvas items are plain elements, which Tab skips unless
    /// they ask for a place in the order.
    #[test]
    fn flow_rows_and_canvas_items_are_tab_stops() {
        let source = include_str!("workspace.rs");
        for id in ["flow-row-{", "node-{", "connect-{", "edge-card-{"] {
            let at = source
                .find(&format!("(\"{id}"))
                .unwrap_or_else(|| panic!("no element {id}"));
            let element = &source[at..];
            let element = &element[..element.len().min(3500)];
            assert!(element.contains(".tab_index(0)"), "{id} is not a Tab stop");
        }
    }
}
