//! An editable trigger keeps text focus while its suggestions are open.
use super::*;
use crate::components::input::Input;

pub(super) struct Placement {
    pub above: bool,
    #[cfg(target_os = "android")]
    pub top: Pixels,
    pub height: Pixels,
}

pub(super) fn placement(
    trigger: Bounds<Pixels>,
    rows: usize,
    window: &Window,
    cx: &App,
) -> Placement {
    let insets = popup_insets(window, cx);
    let below =
        (window.viewport_size().height - insets.bottom - trigger.bottom() - SPACE_1).max(px(0.));
    let above = (trigger.top() - insets.top - SPACE_1).max(px(0.));
    let desired = MENU_ROW_HEIGHT * rows.clamp(1, 8) as f32 + select_inset() * 2.;
    let flip = below < desired && above > below;
    let height = desired.min(if flip { above } else { below }).max(px(1.));
    Placement {
        above: flip,
        #[cfg(target_os = "android")]
        top: if flip {
            trigger.top() - SPACE_1 - height
        } else {
            trigger.bottom() + SPACE_1
        },
        height,
    }
}

impl DropdownState {
    pub fn for_input(input: &Entity<Input>, window: &mut Window, cx: &mut App) -> Entity<Self> {
        window.use_keyed_state(("suggestions", input.entity_id()), cx, |window, cx| {
            let focus = input.focus_handle(cx);
            let mut state = Self::with_focus(focus.clone(), window, cx);
            state.input = Some(input.downgrade());
            cx.on_focus(&focus, window, |menu, window, cx| {
                menu.open(None, menu.item_count, window, cx)
            })
            .detach();
            let mut query = input.read(cx).text().to_owned();
            cx.observe_in(input, window, move |menu, input, window, cx| {
                let text = input.read(cx).text();
                if text != query {
                    query = text.to_owned();
                    if menu.focus.is_focused(window) && !text.is_empty() {
                        menu.open(None, menu.item_count, window, cx);
                    }
                    if menu.is_open() { menu.show_row(None, cx); }
                }
            })
            .detach();
            state
        })
    }
}

impl DropdownContent {
    pub fn hint(mut self, text: impl Into<SharedString>) -> Self {
        self.hint = Some(text.into());
        self
    }

    pub fn suggestions(
        state: &Entity<DropdownState>,
        field: Div,
        input: &Entity<Input>,
        options: impl FnOnce(&str) -> Self,
        submit_input: impl Fn(&mut App) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) -> Stateful<Div> {
        let menu = state.read(cx);
        let open = menu.is_open();
        let progress = menu.progress(window, cx);
        let rendered_query = input.read(cx).text().to_owned();
        // The input clears on dismissal. Keep the filtered rows in place until their fade ends.
        let query = if open { &rendered_query } else { &menu.dismissed_query };
        let filtered = !query.trim().is_empty();
        let content = if progress.is_some() { options(query) } else { Self::new() };
        let actions: Vec<_> = content
            .items
            .iter()
            .map(|item| item.on_select.clone())
            .collect();
        // Include the empty-result line and leave room for a footer divider.
        let rows = (actions.len() + usize::from(content.hint.is_some())).max(1);
        state.update(cx, |menu, _| {
            menu.item_count = rows;
            if open || progress.is_none() { menu.dismissed_query.clear(); }
        });
        let menu = state.read(cx);
        let highlighted = menu
            .highlighted
            .filter(|i| *i < actions.len())
            .or_else(|| (filtered && !actions.is_empty()).then_some(0));
        let measured = state.clone();
        let key_state = state.clone();
        let click_state = state.clone();
        let key_input = input.clone();
        let click_input = input.clone();
        div()
            .relative()
            .w_full()
            .min_w_0()
            .on_children_prepainted(move |children, _, cx| {
                if let Some(bounds) = children.first() {
                    measured.update(cx, |menu, cx| {
                        if menu.trigger_bounds != Some(*bounds) {
                            menu.trigger_bounds = Some(*bounds);
                            if menu.is_open() {
                                cx.notify();
                            }
                        }
                    });
                }
            })
            .id(("suggestion-field", input.entity_id()))
            .capture_key_down(move |event, window, cx| {
                let key = &event.keystroke;
                if !key_input.focus_handle(cx).is_focused(window)
                    || key_input.read(cx).is_composing()
                    || (key.modifiers.modified()
                        && !(key.key == "tab" && key.modifiers == Modifiers::shift()))
                {
                    return;
                }
                let open = key_state.read(cx).is_open();
                match key.key.as_str() {
                    "up" | "down" => key_state.update(cx, |menu, cx| {
                        menu.open(None, rows, window, cx);
                        if !actions.is_empty() {
                            let index = match (highlighted, key.key.as_str()) {
                                (Some(i), "down") => (i + 1) % actions.len(),
                                (Some(i), _) => (i + actions.len() - 1) % actions.len(),
                                (None, "down") => 0,
                                _ => actions.len() - 1,
                            };
                            menu.highlight(Some(index), cx);
                            menu.scroll.scroll_to_item(index);
                        }
                    }),
                    "enter" if open || !key_input.read(cx).text().trim().is_empty() => {
                        if !event.is_held {
                            let text = key_input.read(cx).text();
                            // Only explicit keyboard navigation can override the current input.
                            // A paste or IME commit can arrive after these rows were rendered.
                            if open
                                && text == rendered_query
                                && let Some(index) = key_state.read(cx).highlighted
                                && let Some(action) = actions.get(index)
                            {
                                action(window, cx);
                            } else if !text.trim().is_empty() {
                                submit_input(cx);
                            }
                        }
                    }
                    "escape" if open => key_state.update(cx, DropdownState::dismiss),
                    "tab" if open => {
                        key_state.update(cx, DropdownState::dismiss);
                        if key.modifiers.shift {
                            window.focus_prev(cx);
                        } else {
                            window.focus_next(cx);
                        }
                    }
                    _ => return,
                }
                window.prevent_default();
                cx.stop_propagation();
            })
            .child(
                field.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                    #[cfg(target_os = "android")]
                    if !click_input
                        .read(cx)
                        .text_bounds()
                        .is_some_and(|b| b.contains(&_event.position))
                    {
                        click_input.update(cx, |field, cx| field.edit_at_end(window, cx));
                    }
                    click_input.focus_handle(cx).focus(window, cx);
                    click_state.update(cx, |menu, cx| menu.open(None, rows, window, cx));
                    window.prevent_default();
                }),
            )
            .when_some(progress, |root, progress| {
                root.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .size(px(0.))
                        .child(content.popup(
                            state,
                            highlighted,
                            DropdownLayout::Suggestions,
                            progress,
                            window,
                            cx,
                        )),
                )
            })
    }
}
