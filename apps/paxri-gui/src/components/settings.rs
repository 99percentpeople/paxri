//! Desktop-specific text preference control for the shared settings rows.
use super::{Input, input::EditingFinished};
use gpui::{prelude::*, *};
use std::collections::VecDeque;

pub(crate) use paxri_pages::settings::controls::setting_field;

/// An editable preference that commits on Enter or blur and reconciles gateway replies.
pub(crate) struct TextSetting {
    input: Entity<Input>,
    saved: String,
    pending: VecDeque<String>,
}

impl TextSetting {
    pub fn new<V: 'static>(
        placeholder: &str,
        commit: impl Fn(&mut V, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> Self {
        let input = Input::setting(placeholder, cx);
        cx.subscribe(&input, move |view, _, _: &EditingFinished, cx| {
            commit(view, cx);
            cx.notify();
        })
        .detach();
        Self {
            input,
            saved: String::new(),
            pending: VecDeque::new(),
        }
    }

    pub fn render(&self) -> Div {
        setting_field(self.input.clone())
    }

    pub fn set_placeholder(&self, placeholder: &str, cx: &mut App) {
        self.input
            .update(cx, |field, cx| field.set_placeholder(placeholder, cx));
    }

    pub fn sync(&mut self, value: &str, cx: &mut App) {
        if self.saved == value {
            return;
        }
        self.input.update(cx, |field, cx| {
            if self.pending.is_empty() && field.text() == self.saved && !field.is_composing() {
                field.set_text(value, cx);
            }
        });
        self.saved = value.to_owned();
    }

    pub fn changed_value(&mut self, cx: &mut App) -> Option<String> {
        let value = self.input.read(cx).text().trim().to_owned();
        if value == *self.pending.back().unwrap_or(&self.saved) {
            self.input
                .update(cx, |field, cx| field.set_text(&value, cx));
            return None;
        }
        self.pending.push_back(value.clone());
        Some(value)
    }

    pub fn finish(&mut self, outcome: &Result<(), String>, cx: &mut App) {
        let Some(sent) = self.pending.pop_front() else {
            return;
        };
        let field = self.input.read(cx);
        if !self.pending.is_empty() || field.is_composing() || field.text().trim() != sent {
            return;
        }
        match outcome {
            Ok(()) => {
                self.input
                    .update(cx, |field, cx| field.set_text(&self.saved, cx));
            }
            Err(error) => super::notify_active(error.clone(), cx),
        }
    }
}
