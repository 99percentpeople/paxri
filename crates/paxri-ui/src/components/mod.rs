mod button;
pub mod caret;
mod controls;
mod switch;
pub use switch::Switch;
mod disclosure;
pub use disclosure::Disclosure;
mod drag_scroll;
pub use drag_scroll::DragScroll;
mod dropdown;
mod filter_toolbar;
pub use filter_toolbar::FilterToolbar;
mod select;
mod shortcut_recorder;
pub use shortcut_recorder::ShortcutRecorder;
pub use dropdown::{ActionsMenu, ActiveDropdown, Dropdown, DropdownContent, DropdownState, DropdownTrigger};
pub use select::Select;
pub mod focus;
pub mod input;
mod icons;
mod list_item;
mod list_view;
pub use list_view::ListView;
mod overlay_motion;
pub use overlay_motion::OverlayMotion;
mod modal;
pub use modal::ModalDialog;
mod scrollbar;
pub use scrollbar::{ListScrollArea, ListScrollHandle, ScrollArea, ScrollMetrics, ScrollSource, Scrollbar};
mod list_state;
pub use list_state::ListState;
mod tooltip;
mod toast;
pub use toast::Toast;
use crate::theme::{
    self, CARD_INNER_RADIUS, CONTROL_RADIUS, PANEL_RADIUS, Palette, SPACE_1, SPACE_2, SPACE_3,
    SPACE_4, TextRole, TypographyExt,
};
pub use button::{Button, ButtonVariant, FLOATING_ACTION_CLEARANCE, floating_corner};
use gpui::{prelude::*, *};
pub use icons::Icon;
pub use list_item::{ListItem, list_title};
pub use tooltip::{
    TOOLTIP_CURSOR_OFFSET, TOOLTIP_ELEMENT_OFFSET, TooltipAnchor, TooltipOptions, TooltipPlacement,
    tooltip, tooltip_at, tooltip_with,
};
#[derive(Clone, Copy)]
pub struct Ui {
    pub colors: &'static Palette,
    floating_scale: f32,
}

impl Ui {
    pub fn new(window: &Window, cx: &App) -> Self {
        Self {
            colors: theme::palette(window, cx),
            floating_scale: 1.,
        }
    }

    pub fn with_floating_scale(self, floating_scale: f32) -> Self {
        Self { floating_scale: floating_scale.clamp(0., 1.), ..self }
    }

    pub fn section(self) -> Div {
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .gap(SPACE_3)
    }

    pub fn separator(self) -> Div {
        div()
            .w_full()
            .h(px(1.))
            .flex_none()
            .bg(rgb(self.colors.border))
    }

    pub fn muted(self, text: impl Into<SharedString>) -> Div {
        div()
            .text_role(TextRole::Body)
            .text_color(rgb(self.colors.muted_foreground))
            .child(text.into())
    }

    pub fn caption(self, text: impl Into<SharedString>) -> Div {
        div()
            .text_role(TextRole::Caption)
            .text_color(rgb(self.colors.muted_foreground))
            .child(text.into())
    }

    pub fn labeled(self, label: impl Into<SharedString>, control: impl IntoElement) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .flex_1()
            .min_w(px(165.))
            .child(self.muted(label))
            .child(control)
    }

    pub fn labeled_with_tip(
        self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        tip: impl Into<SharedString>,
        control: impl IntoElement,
    ) -> Div {
        let heading = div()
            .flex()
            .items_center()
            .gap(SPACE_1)
            .child(self.muted(label))
            .child(
                div()
                    .id(id)
                    .size(px(14.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .text_color(rgb(self.colors.muted_foreground))
                    .hover(|s| s.text_color(rgb(self.colors.canvas.foreground)))
                    .cursor_default()
                    .tooltip(tooltip(tip.into()))
                    .child(Icon::Info.draw(14.)),
            );
        div()
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .flex_1()
            .min_w(px(165.))
            .child(heading)
            .child(control)
    }

    pub fn device_icon(self, platform: paxri_config::DevicePlatform) -> Div {
        self.icon_tile(Icon::device(platform), 34., 20.)
    }

    pub fn icon_tile(self, icon: Icon, size: f32, glyph: f32) -> Div {
        div()
            .size(px(size))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(CONTROL_RADIUS)
            .bg(rgb(self.colors.accent.background))
            .text_color(rgb(self.colors.accent.foreground))
            .child(icon.draw(glyph))
    }

    pub fn alert(self, message: impl Into<SharedString>) -> Div {
        div()
            .px(SPACE_4)
            .py(SPACE_2)
            .bg(rgb(self.colors.alert.background))
            .text_color(rgb(self.colors.alert.foreground))
            .text_role(TextRole::Body)
            .child(message.into())
    }

    pub fn status_badge(self, label: &'static str, dot: u32) -> Div {
        div()
            .flex()
            .items_center()
            .gap(SPACE_2)
            .flex_none()
            .px(SPACE_2)
            .py(SPACE_1)
            .rounded_full()
            .border_1()
            .border_color(rgb(self.colors.border))
            .bg(rgb(self.colors.card))
            .text_role(TextRole::Badge)
            .child(div().size(px(7.)).rounded_full().bg(rgb(dot)))
            .child(label)
    }

    pub fn page_heading(
        self,
        icon: Icon,
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
    ) -> Div {
        let title = single_line(div())
            .text_role(TextRole::PageTitle)
            .child(title.into());
        let detail = single_line(self.muted(subtitle.into())).w_full();
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(SPACE_3)
            .child(self.icon_tile(icon, 48., 25.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(title)
                    .child(detail),
            )
    }

    pub fn section_heading(self, label: &'static str, count: usize) -> Div {
        div()
            .w_full()
            .min_w_0()
            .px_1()
            .flex()
            .items_center()
            .gap_2()
            .child(self.caption(label).font_weight(FontWeight::SEMIBOLD))
            .child(
                div()
                    .rounded_full()
                    .bg(rgb(self.colors.accent.background))
                    .text_color(rgb(self.colors.muted_foreground))
                    .px(px(7.))
                    .py(px(1.))
                    .text_role(TextRole::Badge)
                    .child(count.to_string()),
            )
    }

    pub fn grouped_card(self) -> Div {
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(PANEL_RADIUS)
            .border_1()
            .border_color(rgb(self.colors.border))
            .bg(rgb(self.colors.card))
            .overflow_hidden()
    }

    /// Wrap flush rows in a rounded card with matching inner corner radii and dividers.
    pub fn card_list<E: Styled + IntoElement>(self, rows: impl IntoIterator<Item = E>) -> Div {
        let rows: Vec<E> = rows.into_iter().collect();
        let last = rows.len().saturating_sub(1);
        let mut card = self.grouped_card();
        for (index, row) in rows.into_iter().enumerate() {
            if index > 0 {
                card = card.child(self.separator());
            }
            card = card.child(card_row_corners(row, index == 0, index == last));
        }
        card
    }
}

/// Round flush row corners to stay inside a `1px`-bordered `PANEL_RADIUS` card.
pub fn card_row_corners<E: Styled>(mut row: E, top: bool, bottom: bool) -> E {
    if top {
        row = row.rounded_t(CARD_INNER_RADIUS);
    }
    if bottom {
        row = row.rounded_b(CARD_INNER_RADIUS);
    }
    row
}

pub fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .text_role(TextRole::Section)
        .child(text.into())
}

/// Keep text on a single line and truncate overflow with an ellipsis.
pub fn single_line<E: Styled>(element: E) -> E {
    element.min_w_0().truncate()
}

pub fn row() -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap(SPACE_2)
        .items_center()
        .justify_between()
}

pub fn actions() -> Div {
    div().flex().flex_wrap().items_center().gap(SPACE_2)
}

pub fn form_row() -> Div {
    div().flex().flex_wrap().gap(SPACE_3)
}

pub fn byte_at_utf16(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (byte, c) in text.char_indices() {
        if units + c.len_utf16() > offset {
            return byte;
        }
        units += c.len_utf16();
    }
    text.len()
}
