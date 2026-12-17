use super::*;
use crate::{
    components::{Button, ButtonVariant, Icon},
    theme::CONTROL_RADIUS,
};
use std::time::Instant;

/// Only tabs participate in scrolling, measurement and reordering.
#[derive(IntoElement)]
pub struct DockTabs<K: Clone + PartialEq + 'static> {
    pub(super) state: Entity<DockState<K>>,
    root: Div,
    id: ElementId,
    items: Vec<(K, Stateful<Div>)>,
    trailing: Option<AnyElement>,
    sidebar_content: Option<AnyElement>,
    pub(super) drag: Option<DockDrag<K>>,
    pub(super) floating: Option<K>,
    indent: Pixels,
}

impl<K: Clone + PartialEq + 'static> DockTabs<K> {
    pub fn new(id: impl Into<ElementId>, state: &Entity<DockState<K>>) -> Self {
        Self {
            state: state.clone(),
            root: div(),
            id: id.into(),
            items: vec![],
            trailing: None,
            sidebar_content: None,
            drag: None,
            floating: None,
            indent: px(0.),
        }
    }

    pub fn item(mut self, key: K, tab: Stateful<Div>) -> Self {
        self.items.push((key, tab));
        self
    }

    /// Keep tracking a press across the caption, panel and window edges.
    pub fn capture_mouse_move(
        mut self,
        listener: impl Fn(&MouseMoveEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.root = self.root.child(
            canvas(
                |_, _, _| (),
                move |_, _, w, _| {
                    w.on_mouse_event(move |e: &MouseMoveEvent, phase, w, cx| {
                        if phase.capture() {
                            listener(e, w, cx);
                        }
                    });
                },
            )
            .absolute()
            .inset_0(),
        );
        self
    }

    pub fn indent(mut self, indent: Pixels) -> Self {
        self.indent = indent;
        self
    }

    pub fn sidebar_content(mut self, content: impl IntoElement) -> Self {
        self.sidebar_content = Some(content.into_any_element());
        self
    }

    pub fn trailing(mut self, action: impl IntoElement) -> Self {
        self.trailing = Some(action.into_any_element());
        self
    }

    pub(super) fn len(&self) -> usize {
        self.items.len()
    }
}

impl<K: Clone + PartialEq + 'static> InteractiveElement for DockTabs<K> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.root.interactivity()
    }
}

impl<K: Clone + PartialEq + 'static> RenderOnce for DockTabs<K> {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let ui = Ui::new(w, cx);
        let mut items = self.items;
        let dragging = self.drag.is_some();
        let now = Instant::now();
        let (animate, indent) = self.state.update(cx, |layout, cx| {
            if self.floating.is_none() && layout.motion.floating().is_some() {
                layout.motion = Default::default();
            }
            // Update first so preview, hit testing and drop all use the same offset.
            let cursor = self.drag.as_ref().map(|drag| drag.cursor).filter(|p| layout.zone.contains(p));
            let axis = state::tab_axis(layout.placement());
            layout.drag_scroll.update(&layout.scroll, axis, cursor, w);
            let animate = layout.motion.begin_frame(dragging, cx.reduce_motion());
            if layout.motion.advance_tabs(now, dragging) {
                w.request_animation_frame();
            }
            let indent = if cx.reduce_motion() { self.indent } else { layout.motion.indent(self.indent, now) };
            (animate, indent)
        });
        if indent != self.indent {
            w.request_animation_frame();
        }
        let layout = self.state.read(cx);
        let placement = layout.placement();
        let arrows = layout.scroll_arrows;
        let scroll = layout.scroll.clone();
        if let Some(drag) = &self.drag {
            drag.reorder(&mut items, layout, |(key, _)| key);
        }
        // Keep the resting slots while reordering. An incoming tab needs one new measurement.
        let measure = self
            .drag
            .as_ref()
            .is_none_or(|drag| layout.bounds(&drag.page).is_none());
        let mut strip = div();
        let mut keys = Vec::with_capacity(items.len() + layout.motion.closing.len());
        let mut closing = layout.motion.closing.iter().peekable();
        let mut items = items.into_iter();
        for index in 0..=items.len() {
            while let Some(snapshot) = closing.next_if(|tab| tab.before == index) {
                strip = strip.child(snapshot.render(ui, layout.settings(), now));
                // Keep the scroll index, but exclude this slot from live tab geometry.
                keys.push(None);
            }
            let Some((key, tab)) = items.next() else { break };
            let moving = self.floating.as_ref() == Some(&key);
            let tab = tab.cursor_pointer()
                .on_mouse_down(MouseButton::Left, {
                    let scroll = scroll.clone();
                    move |_, _, _| scroll.cancel_scroll_animation()
                })
                .when(moving, |t| t.opacity(0.))
                .when(indent > px(0.), |t| match placement {
                    DockPlacement::Top => t.ml(indent),
                    DockPlacement::Left => t.mt(indent),
                });
            strip = if let Some(amount) = layout.motion.opening(&key, now) {
                strip.child(transition(placement, size(TAB_MAX_WIDTH, BUTTON_HEIGHT), amount, tab))
            } else if animate && !moving {
                strip.child(motion::SlidingTab {
                    state: self.state.clone(),
                    key: key.clone(),
                    index: keys.len(),
                    child: tab.into_any_element(),
                    dragging,
                    now,
                })
            } else {
                strip.child(tab)
            };
            keys.push(Some(key));
        }
        let viewport = scroll.clone();
        let button_height = top_tab_height(w);
        let strip = strip
            .on_children_prepainted(move |_, w, cx| {
                self.state.update(cx, |layout, _| {
                    if measure {
                        layout.tabs.clear();
                        layout
                            .tabs
                            .extend(keys.iter().enumerate().filter_map(|(index, key)| {
                                Some((key.clone()?, scroll.bounds_for_item(index)?))
                            }));
                    }
                    if placement == DockPlacement::Top {
                        let next = arrows.measure(scroll.max_offset().x, scroll.offset().x);
                        if next != arrows {
                            layout.scroll_arrows = next;
                            w.request_animation_frame();
                            if next.visible() != arrows.visible() {
                                // Reveal against the final viewport once the buttons have been laid out.
                                return;
                            }
                        }
                    }
                    if !dragging
                        && let Some(key) = layout.pending_reveal.take()
                        && let Some(index) = keys.iter().position(|tab| tab.as_ref() == Some(&key))
                    {
                        scroll.scroll_to_item(index);
                        if layout.motion.opening(&key, now).is_some() {
                            layout.pending_reveal = Some(key);
                        }
                        w.request_animation_frame();
                    }
                });
            })
            .id(self.id)
            .track_scroll(&layout.scroll)
            .smooth_scroll_wheel()
            .flex()
            .gap(SPACE_1)
            .py(SPACE_1);
        let root = self
            .root
            .flex()
            .min_w_0()
            .items_center()
            .bg(rgb(ui.colors.chrome.background));
        match placement {
            DockPlacement::Top => root
                .h_full()
                .px(SPACE_1)
                .gap(SPACE_1)
                .when(arrows.visible(), |row| {
                    row.child(scroll_button(ui, &viewport, ScrollDirection::Left, arrows.left, button_height))
                })
                .child(strip.min_w_0().h_full().items_center().overflow_x_scroll())
                .when(arrows.visible(), |row| {
                    row.child(scroll_button(ui, &viewport, ScrollDirection::Right, arrows.right, button_height))
                })
                .when_some(self.trailing, |row, action| {
                    row.child(div().flex_none().child(action))
                }),
            DockPlacement::Left => root
                .size_full()
                .flex_col()
                .child(
                    strip
                        .w_full()
                        .px(SPACE_1)
                        .min_h_0()
                        .flex_col()
                        .items_center()
                        .when(self.sidebar_content.is_some(), |strip| {
                            strip.max_h(relative(0.45))
                        })
                        .overflow_y_scroll(),
                )
                .when_some(self.trailing, |root, action| {
                    let row = div().flex_none().w_full().flex().pb(SPACE_1);
                    root.child(row.px(SPACE_1).child(div().w_full().child(action)))
                })
                .when_some(self.sidebar_content, |root, content| {
                    root.child(
                        div()
                            .w_full()
                            .min_h_0()
                            .flex_1()
                            .border_t_1()
                            .border_color(rgb(ui.colors.border))
                            .child(content),
                    )
                }),
        }
    }
}

impl motion::ClosingTab {
    fn render(&self, ui: Ui, settings: DockSettings, now: Instant) -> Div {
        let face = tab(ui, settings, self.icon, self.label.clone(), self.selected, Some(tab_close(ui)))
            .h(self.size.height)
            .opacity(self.opacity);
        transition(settings.placement, self.size, self.remaining(now), face)
    }
}

// Clip the face along the strip without squeezing the label and close button together.
fn transition(placement: DockPlacement, size: Size<Pixels>, amount: f32, face: impl IntoElement) -> Div {
    let clip = div().flex().flex_none().overflow_hidden().opacity(amount).child(face);
    match placement {
        DockPlacement::Top => clip.h_full().max_w(size.width * amount),
        DockPlacement::Left => clip.w_full().items_center().h(size.height * amount),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) struct ScrollArrows {
    left: bool,
    right: bool,
}

impl ScrollArrows {
    fn visible(self) -> bool {
        self.left || self.right
    }

    fn measure(self, overflow: Pixels, offset: Pixels) -> Self {
        // When both buttons are present, their space is available to the tabs
        // again as soon as the whole strip would fit without them.
        let reserved = if self.visible() { (BUTTON_HEIGHT + SPACE_1) * 2. } else { px(0.) };
        if overflow <= reserved {
            return Self::default();
        }
        Self {
            left: -offset > px(0.),
            right: -offset < overflow,
        }
    }
}

#[derive(Clone, Copy)]
enum ScrollDirection {
    Left,
    Right,
}

fn scroll_button(ui: Ui, viewport: &ScrollHandle, side: ScrollDirection, enabled: bool, height: Pixels) -> Button {
    let (id, icon, label) = match side {
        ScrollDirection::Left => ("scroll-tabs-left", Icon::ChevronLeft, "Scroll tabs left"),
        ScrollDirection::Right => ("scroll-tabs-right", Icon::ChevronRight, "Scroll tabs right"),
    };
    let viewport = viewport.clone();
    ui.icon_button(ButtonVariant::Ghost, id, icon, label)
        .max_height(height)
        .disabled(!enabled)
        .on_mouse_down(MouseButton::Left, |_, w, _| w.prevent_default())
        .when(enabled, |button| {
            button.on_click(move |_, w, cx| {
                let step = viewport.bounds().size.width;
                let delta = match side {
                    ScrollDirection::Left => step,
                    ScrollDirection::Right => -step,
                };
                viewport.smooth_scroll_by(point(delta, px(0.)), w, cx);
            })
        })
}

pub(super) fn preview<K: Clone + PartialEq + 'static>(
    state: Entity<DockState<K>>,
    page: K,
    drag: Option<DockDrag<K>>,
    tab: Div,
) -> impl IntoElement {
    canvas(
        move |_, w, cx| {
            // Sample after the strip and the caption have prepainted, including on the first frame after docking.
            let (zone, bounds, lift) = state.update(cx, |layout, cx| {
                let slot = layout.bounds(&page)?;
                let mut bounds = drag.as_ref().map_or(slot, |d| d.projected(slot, layout));
                let axis = state::tab_axis(layout.placement());
                let scroll = layout.scroll.offset().along(axis);
                let mut lift = 0.;
                if !cx.reduce_motion() {
                    let (position, progress, animate) = layout.motion.preview(
                        page, bounds.origin.along(axis) - scroll, drag.is_some(), Instant::now(),
                    );
                    bounds.origin = bounds.origin.apply_along(axis, |_| w.pixel_snap(position + scroll));
                    lift = progress;
                    if animate {
                        w.request_animation_frame();
                    }
                }
                Some((layout.zone, bounds, lift))
            })?;
            let mut preview = div()
                .size_full()
                .overflow_hidden()
                .child(
                    tab.absolute()
                        .left(bounds.left() - zone.left())
                        .top(bounds.top() - zone.top())
                        .w(bounds.size.width)
                        .h(bounds.size.height)
                        .shadow_sm(),
                )
                .into_any_element();
            preview.prepaint_as_root(zone.origin, zone.size.into(), w, cx);
            Some((preview, bounds.center(), lift))
        },
        |_, preview, w, cx| {
            if let Some((mut preview, center, lift)) = preview {
                let scale = 1. + 0.035 * lift;
                w.with_paint_scale(center, size(scale, scale), |w| preview.paint(w, cx));
            }
        },
    )
    .absolute()
    .inset_0()
}

pub fn tab(
    ui: Ui,
    settings: DockSettings,
    icon: Icon,
    label: impl IntoElement,
    selected: bool,
    close: Option<impl IntoElement>,
) -> Div {
    let tab = div()
        .flex_none()
        .flex()
        .items_center()
        .rounded(CONTROL_RADIUS)
        .text_role(TextRole::Label)
        .border_1()
        .border_color(transparent_black())
        .text_color(rgb(ui.colors.muted_foreground))
        .when(!selected, |tab| tab.hover(|s| s.bg(rgb(ui.colors.tab_hover))))
        .when(selected, |tab| {
            tab.bg(rgb(ui.colors.card))
                .border_color(rgb(ui.colors.border))
                .text_color(rgb(ui.colors.accent.foreground))
        });
    let tab = match settings.placement {
        DockPlacement::Top => tab.h_full().min_w(TAB_MIN_WIDTH).max_w(TAB_MAX_WIDTH),
        DockPlacement::Left => tab.h(BUTTON_HEIGHT).w_full().min_w_0(),
    };
    tab.overflow_hidden()
        .px(SPACE_3)
        .gap(SPACE_2)
        .child(icon.draw(16.))
        .child(div().min_w_0().flex_grow(1.).truncate().child(label))
        .children(close)
}

pub fn tab_close(ui: Ui) -> Div {
    div()
        .size(px(20.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(crate::theme::RADIUS_SM)
        .text_color(rgb(ui.colors.muted_foreground))
        .child(Icon::Close.draw(14.))
}

pub fn tab_close_button(
    ui: Ui,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let hover = ui.colors.secondary_hover;
    tab_close(ui)
        .id("close-tab")
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(hover)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |event, w, cx| {
            cx.stop_propagation();
            on_close(event, w, cx);
        })
}

#[cfg(test)]
mod tests {
    use super::{BUTTON_HEIGHT, SPACE_1, ScrollArrows};
    use gpui::px;

    #[test]
    fn scroll_arrows_release_their_space_as_soon_as_the_tabs_fit() {
        let hidden = ScrollArrows::default();
        let at_start = ScrollArrows { left: false, right: true };
        let at_end = ScrollArrows { left: true, right: false };
        let buttons = (BUTTON_HEIGHT + SPACE_1) * 2.;
        let overflow = buttons + px(1.);

        assert_eq!(hidden.measure(px(1.), px(-0.)), at_start);
        assert_eq!(at_start.measure(overflow, px(0.)), at_start);
        assert_eq!(at_start.measure(overflow, -overflow), at_end);
        assert_eq!(at_end.measure(buttons, -buttons), hidden);
        assert_eq!(hidden.measure(px(0.), px(0.)), hidden);
    }
}
