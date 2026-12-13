//! Inline details with a caller-supplied trigger and a naturally sized body.
use super::{Icon, OverlayMotion};
use gpui::{prelude::*, *};
use std::cell::Cell;

#[derive(Default)]
struct State {
    motion: OverlayMotion,
    height: Cell<Pixels>,
}

pub struct Disclosure(Entity<State>);

impl Disclosure {
    /// Keep the disclosure state when the owner navigates away from this page.
    pub fn new<V: 'static>(cx: &mut Context<V>) -> Self {
        let state = cx.new(|_| State::default());
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        Self(state)
    }

    /// Scope the disclosure state to a row, using its stable identity across refreshes.
    pub fn local(id: impl Into<ElementId>, window: &mut Window, cx: &mut App) -> Self {
        Self(window.use_keyed_state(id, cx, |_, _| State::default()))
    }

    pub fn is_open(&self, cx: &App) -> bool {
        self.0.read(cx).motion.is_open()
    }

    pub fn trigger<T: StatefulInteractiveElement>(&self, trigger: T, cx: &App) -> T {
        let state = self.0.clone();
        trigger.aria_expanded(self.is_open(cx)).on_click(move |_, _, cx| {
            state.update(cx, |state, cx| {
                state.motion.set_open(!state.motion.is_open(), cx);
                cx.notify();
            });
        })
    }

    pub fn chevron(&self, size: f32, cx: &App) -> impl IntoElement + use<> {
        let progress = self.0.read(cx).motion.sample(cx).unwrap_or_default();
        Icon::ChevronRight.draw_rotated(size, progress * 90.)
    }

    /// Include spacing and separators in the body so they collapse along with it.
    pub fn body(&self, cx: &App, content: impl FnOnce() -> Div) -> Option<Div> {
        let state = self.0.read(cx);
        let progress = state.motion.sample(cx)?;
        let measured = self.0.clone();
        let animating = state.motion.is_animating(progress);
        // Lay out the child at full height even when the viewport starts at zero.
        // Once open, use automatic height and track changes for the next close.
        Some(
            div()
                .w_full()
                .min_w_0()
                .min_h_0()
                .flex_none()
                .flex()
                .flex_col()
                .overflow_hidden()
                .when(progress < 1., |d| d.h(state.height.get() * progress))
                .child(content().w_full().min_w_0().flex_none())
                .on_children_prepainted(move |bounds, window, cx| {
                    if let Some(child) = bounds.first() {
                        measured.read(cx).height.set(child.size.height);
                    }
                    if animating {
                        window.request_animation_frame();
                    }
                }),
        )
    }
}
