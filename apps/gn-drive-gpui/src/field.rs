//! A text field on Kit's `Input` and `Textarea`.
//!
//! The window fills and reads its fields from places that hold no `Window`:
//! engine replies, the dev channel, a picked folder. This keeps the text beside
//! the Kit state, so both work from any `Context`.

use gpui::{
    AnyWindowHandle, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    Render, SharedString, Subscription, Window, div, prelude::*,
};
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{
    Input, InputEvent as KitInputEvent, InputState, Textarea, TextareaState,
};

pub(crate) enum InputEvent {
    Changed,
    /// Enter in a one-line field.
    Submit,
}

#[derive(Clone)]
enum Inner {
    Line(Entity<InputState>),
    Area(Entity<TextareaState>),
}

pub(crate) struct TextInput {
    inner: Inner,
    window: AnyWindowHandle,
    value: String,
    disabled: bool,
    masked: bool,
    _subscription: Subscription,
}

impl EventEmitter<InputEvent> for TextInput {}

impl TextInput {
    /// One line.
    pub(crate) fn line(
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::one_line(placeholder.into(), false, window, cx)
    }

    /// One line shown as dots.
    pub(crate) fn secret(
        placeholder: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::one_line(placeholder.into(), true, window, cx)
    }

    fn one_line(
        placeholder: SharedString,
        masked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .masked(masked)
        });
        let subscription = cx.subscribe(&state, |this, state, event: &KitInputEvent, cx| {
            let value = state.read(cx).value();
            this.typed(value, event, cx);
        });
        Self {
            inner: Inner::Line(state),
            window: window.window_handle(),
            value: String::new(),
            disabled: false,
            masked,
            _subscription: subscription,
        }
    }

    /// Several lines, growing from `min` to `max` rows.
    pub(crate) fn area(
        placeholder: impl Into<SharedString>,
        min: usize,
        max: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = placeholder.into();
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(placeholder)
                .auto_grow(min, max)
        });
        let subscription = cx.subscribe(&state, |this, state, event: &KitInputEvent, cx| {
            let value = state.read(cx).value();
            this.typed(value, event, cx);
        });
        Self {
            inner: Inner::Area(state),
            window: window.window_handle(),
            value: String::new(),
            disabled: false,
            masked: false,
            _subscription: subscription,
        }
    }

    fn typed(&mut self, value: SharedString, event: &KitInputEvent, cx: &mut Context<Self>) {
        match event {
            KitInputEvent::Change => {
                self.value = value.to_string();
                cx.emit(InputEvent::Changed);
                cx.notify();
            }
            KitInputEvent::PressEnter { .. } if matches!(self.inner, Inner::Line(_)) => {
                self.value = value.to_string();
                cx.emit(InputEvent::Submit);
            }
            _ => {}
        }
    }

    /// Change the grey hint, for a language switch. Like [`Self::set_text`],
    /// the Kit state follows when the current update ends.
    pub(crate) fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let placeholder = placeholder.into();
        let (window, inner) = (self.window, self.inner.clone());
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| match inner {
                Inner::Line(state) => state.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                }),
                Inner::Area(state) => state.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                }),
            });
        });
    }

    pub(crate) fn text(&self) -> &str {
        &self.value
    }

    /// Replace the text. It reads back at once; the Kit state follows when the
    /// current update ends.
    pub(crate) fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.value = text.into();
        cx.emit(InputEvent::Changed);
        cx.notify();
        let (window, this) = (self.window, cx.entity());
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                let (inner, value) = {
                    let this = this.read(cx);
                    (this.inner.clone(), this.value.clone())
                };
                match inner {
                    Inner::Line(state) => {
                        state.update(cx, |state, cx| state.set_value(value, window, cx))
                    }
                    Inner::Area(state) => {
                        state.update(cx, |state, cx| state.set_value(value, window, cx))
                    }
                }
            });
        });
    }

    pub(crate) fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    pub(crate) fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub(crate) fn is_masked(&self) -> bool {
        self.masked
    }

    pub(crate) fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        self.masked = masked;
        cx.notify();
        let Inner::Line(state) = self.inner.clone() else {
            return;
        };
        let window = self.window;
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| {
                state.update(cx, |state, cx| state.set_masked(masked, window, cx));
            });
        });
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.inner {
            Inner::Line(state) => state.focus_handle(cx),
            Inner::Area(state) => state.focus_handle(cx),
        }
    }
}

impl Render for TextInput {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let field = match &self.inner {
            Inner::Line(state) => Input::new(state)
                .small()
                .disabled(self.disabled)
                .into_any_element(),
            Inner::Area(state) => Textarea::new(state)
                .small()
                .disabled(self.disabled)
                .into_any_element(),
        };
        div().w_full().min_w_0().child(field)
    }
}
