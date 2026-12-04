use super::{OverlayMotion, Ui};
use crate::theme::{CONTROL_RADIUS, SPACE_2, SPACE_3, SPACE_4, TextRole, TypographyExt, safe_area};
use gpui::{prelude::*, *};
use std::{collections::HashMap, time::Duration};

#[derive(Default)]
pub struct Toast {
    visible: HashMap<AnyWindowHandle, (SharedString, Task<()>)>,
    #[cfg(target_os = "android")]
    native: Option<Box<dyn Fn(&str) -> bool>>,
}

impl Global for Toast {}

#[derive(Default)]
struct ToastOverlay {
    message: Option<SharedString>,
    motion: OverlayMotion,
}

impl Toast {
    #[cfg(target_os = "android")]
    pub fn set_native(show: impl Fn(&str) -> bool + 'static, cx: &mut App) {
        cx.default_global::<Self>().native = Some(Box::new(show));
    }

    pub fn show(message: impl Into<SharedString>, target: AnyWindowHandle, cx: &mut App) {
        let message = message.into();
        #[cfg(target_os = "android")]
        if cx
            .try_global::<Self>()
            .and_then(|s| s.native.as_ref())
            .is_some_and(|show| show(&message))
        {
            return;
        }

        let timer = cx.background_executor().timer(Duration::from_secs(3));
        let dismiss = cx.spawn(async move |cx| {
            timer.await;
            let _ = cx.update(|cx| {
                cx.default_global::<Self>().visible.remove(&target);
                let _ = target.update(cx, |_, window, _| window.refresh());
            });
        });
        // Replacing the task also cancels the previous message's timeout.
        cx.default_global::<Self>()
            .visible
            .insert(target, (message, dismiss));
        cx.defer(move |cx| {
            let _ = target.update(cx, |_, window, _| window.refresh());
        });
    }

    pub fn overlay(window: &mut Window, cx: &mut App) -> Option<Div> {
        let message = cx.try_global::<Self>()?.visible.get(&window.window_handle())
            .map(|(text, _)| text.clone());
        let state = window.use_keyed_state("toast-overlay", cx, |_, _| ToastOverlay::default());
        let (message, opacity) = state.update(cx, |state, cx| {
            state.motion.set_open(message.is_some(), cx);
            if let Some(text) = message {
                state.message = Some(text);
            }
            let Some(opacity) = state.motion.progress(window, cx) else {
                state.message = None;
                return None;
            };
            Some((state.message.clone()?, opacity))
        })?;
        let colors = &Ui::new(window, cx).colors.primary;
        let safe = safe_area(cx);
        let layer = div().absolute().left(safe.left).right(safe.right);
        let layer = if cfg!(target_os = "android") {
            layer.bottom(safe.bottom + SPACE_4)
        } else {
            layer.top(SPACE_3)
        };
        Some(
            layer
                .px(SPACE_4)
                .flex()
                .justify_center()
                .child(
                    div()
                        .min_w_0()
                        .max_w(px(400.))
                        .px(SPACE_3)
                        .py(SPACE_2)
                        .rounded(CONTROL_RADIUS)
                        .shadow_md()
                        .bg(rgb(colors.background))
                        .text_color(rgb(colors.foreground))
                        .text_role(TextRole::Body)
                        .opacity(opacity)
                        .child(message),
                ),
        )
    }
}
