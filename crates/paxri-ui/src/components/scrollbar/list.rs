use super::{ScrollMetrics, ScrollSource, Scrollbar};
use gpui::{prelude::*, *};
use std::{
    cell::RefCell,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};

const SCROLL_ANIMATION_DURATION: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug)]
struct ScrollAnimation {
    total: Pixels,
    applied: Pixels,
    started: Instant,
}

impl ScrollAnimation {
    fn remaining(self) -> Pixels {
        self.total - self.applied
    }

    fn step_at(&mut self, elapsed: Duration) -> (Pixels, bool) {
        let t = (elapsed.as_secs_f32() / SCROLL_ANIMATION_DURATION.as_secs_f32()).min(1.);
        let desired = if t >= 1. {
            self.total
        } else {
            self.total * (1. - (1. - t).powi(3))
        };
        let step = desired - self.applied;
        self.applied = desired;
        (step, t >= 1.)
    }
}

fn plan_smooth_scroll(remaining: Pixels, delta: Pixels, min_delta: Pixels, max_delta: Pixels) -> Pixels {
    let reversing = f32::from(remaining) * f32::from(delta) < 0.;
    let base = if reversing { px(0.) } else { remaining };
    (base + delta).clamp(min_delta, max_delta)
}

/// Variable-height virtual list scroll state with smooth discrete wheel scrolling.
#[derive(Clone)]
pub struct ListScrollHandle {
    list: gpui::ListState,
    animation: Rc<RefCell<Option<ScrollAnimation>>>,
}

impl ListScrollHandle {
    pub fn new(alignment: ListAlignment, overdraw: Pixels) -> Self {
        Self {
            list: gpui::ListState::new(0, alignment, overdraw),
            animation: Rc::new(RefCell::new(None)),
        }
    }

    pub fn list_state(&self) -> &gpui::ListState {
        &self.list
    }

    pub fn item_count(&self) -> usize {
        self.list.item_count()
    }

    pub fn logical_scroll_top(&self) -> ListOffset {
        self.list.logical_scroll_top()
    }

    pub fn at_top(&self) -> bool {
        let top = self.list.logical_scroll_top();
        top.item_ix == 0 && top.offset_in_item <= px(2.)
    }

    pub fn reset_with_uniform_height(&self, count: usize, height: Pixels) {
        self.cancel_animation();
        self.list.reset_with_uniform_height(count, height);
    }

    pub fn splice(&self, old_range: Range<usize>, count: usize) {
        self.list.splice(old_range, count);
    }

    pub fn remeasure(&self) {
        self.cancel_animation();
        self.list.remeasure();
    }

    pub fn remeasure_items(&self, range: Range<usize>) {
        self.list.remeasure_items(range);
    }

    pub fn scroll_to_top(&self) {
        self.cancel_animation();
        self.list.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
    }

    pub fn cancel_animation(&self) {
        *self.animation.borrow_mut() = None;
    }

    /// Scroll down by positive `distance` (or up by negative `distance`),
    /// accumulating repeated discrete wheel ticks in the same direction.
    pub fn smooth_scroll_by(&self, distance: Pixels, window: &mut Window, cx: &App) -> bool {
        if distance.is_zero() || self.list.viewport_bounds().size.height <= px(0.) {
            return false;
        }
        let current = -self.list.scroll_px_offset_for_scrollbar().y;
        let max_offset = self.list.max_offset_for_scrollbar().y;
        let min_delta = -current;
        let max_delta = (max_offset - current).max(px(0.));
        let mut animation = self.animation.borrow_mut();
        let remaining = animation.map_or(px(0.), ScrollAnimation::remaining);
        let planned = plan_smooth_scroll(remaining, distance, min_delta, max_delta);
        if planned.is_zero() {
            *animation = None;
            return false;
        }
        if cx.reduce_motion() {
            *animation = None;
            drop(animation);
            self.list.scroll_by(planned);
            window.refresh();
            return true;
        }
        *animation = Some(ScrollAnimation {
            total: planned,
            applied: px(0.),
            started: Instant::now(),
        });
        window.refresh();
        true
    }

    fn advance_animation(&self, window: &Window, cx: &App) {
        let Some(mut animation) = self.animation.borrow_mut().take() else {
            return;
        };
        let was_at_top = self.at_top();
        let current = -self.list.scroll_px_offset_for_scrollbar().y;
        let max_offset = self.list.max_offset_for_scrollbar().y;
        let min_delta = -current;
        let max_delta = (max_offset - current).max(px(0.));
        if cx.reduce_motion() {
            let clamped = animation.remaining().clamp(min_delta, max_delta);
            if !clamped.is_zero() {
                self.list.scroll_by(clamped);
            }
            if was_at_top != self.at_top() {
                window.request_animation_frame();
            }
            return;
        }
        let (step, done) = animation.step_at(animation.started.elapsed());
        let clamped = step.clamp(min_delta, max_delta);
        if !clamped.is_zero() {
            self.list.scroll_by(clamped);
        }
        let hit_edge = (step > px(0.) && clamped <= px(0.)) || (step < px(0.) && clamped >= px(0.));
        if done || hit_edge {
            if was_at_top != self.at_top() {
                window.request_animation_frame();
            }
        } else {
            *self.animation.borrow_mut() = Some(animation);
            window.request_animation_frame();
        }
    }
}

impl ScrollSource for ListScrollHandle {
    fn metrics(&self, _: &App) -> ScrollMetrics {
        ScrollMetrics::new(
            self.list.viewport_bounds().size.height.into(),
            self.list.max_offset_for_scrollbar().y.into(),
            (-self.list.scroll_px_offset_for_scrollbar().y).into(),
        )
    }

    fn page_by(&self, forward: bool, window: &mut Window, cx: &mut App) {
        let height = self.list.viewport_bounds().size.height;
        self.smooth_scroll_by(if forward { height } else { -height }, window, cx);
    }

    fn begin_drag(&self) {
        self.cancel_animation();
        self.list.scrollbar_drag_started();
    }

    fn end_drag(&self) {
        self.list.scrollbar_drag_ended();
    }

    fn scroll_to(&self, offset: f32, _: &mut App) {
        self.cancel_animation();
        self.list.set_offset_from_scrollbar(point(px(0.), px(-offset)));
    }
}

/// A virtualized vertical list viewport paired with a scrollbar and smooth wheel scrolling.
#[derive(IntoElement)]
pub struct ListScrollArea {
    id: ElementId,
    handle: ListScrollHandle,
    render_item: Box<dyn FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static>,
}

impl ListScrollArea {
    pub fn new(
        id: impl Into<ElementId>,
        handle: ListScrollHandle,
        render_item: impl FnMut(usize, &mut Window, &mut App) -> AnyElement + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            handle,
            render_item: Box::new(render_item),
        }
    }
}

impl RenderOnce for ListScrollArea {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let viewport = SmoothList {
            list: list(self.handle.list_state().clone(), self.render_item).size_full(),
            handle: self.handle.clone(),
        };
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(viewport)
            .child(Scrollbar::vertical((self.id, "bar"), self.handle))
    }
}

struct SmoothList {
    list: List,
    handle: ListScrollHandle,
}

struct SmoothListPrepaint {
    hitbox: Hitbox,
    list: ListPrepaintState,
}

impl Element for SmoothList {
    type RequestLayoutState = ();
    type PrepaintState = SmoothListPrepaint;

    fn id(&self) -> Option<ElementId> {
        self.list.id()
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.list.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.handle.advance_animation(window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let list = self.list.prepaint(id, inspector_id, bounds, request_layout, window, cx);
        SmoothListPrepaint { hitbox, list }
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.list.paint(id, inspector_id, bounds, request_layout, &mut prepaint.list, window, cx);
        let hitbox = prepaint.hitbox.clone();
        let handle = self.handle.clone();
        let line_height = window.line_height();
        window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                return;
            }
            if !event.delta.precise() {
                let delta_y = event.delta.pixel_delta(line_height).y;
                if !delta_y.is_zero() {
                    handle.smooth_scroll_by(-delta_y, window, cx);
                    cx.stop_propagation();
                }
            } else {
                handle.cancel_animation();
            }
        });
    }
}

impl IntoElement for SmoothList {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{SCROLL_ANIMATION_DURATION, ScrollAnimation, plan_smooth_scroll};
    use gpui::px;
    use std::time::{Duration, Instant};

    #[test]
    fn smooth_scroll_accumulates_same_direction_and_cancels_on_reversal() {
        assert_eq!(plan_smooth_scroll(px(0.), px(60.), px(-100.), px(500.)), px(60.));
        assert_eq!(plan_smooth_scroll(px(30.), px(60.), px(-100.), px(500.)), px(90.));
        assert_eq!(plan_smooth_scroll(px(30.), px(-40.), px(-100.), px(500.)), px(-40.));
        assert_eq!(plan_smooth_scroll(px(30.), px(600.), px(-100.), px(500.)), px(500.));
        assert_eq!(plan_smooth_scroll(px(0.), px(-60.), px(0.), px(500.)), px(0.));
    }

    #[test]
    fn scroll_animation_eases_out_and_sums_to_total() {
        let mut animation = ScrollAnimation {
            total: px(120.),
            applied: px(0.),
            started: Instant::now(),
        };
        let (first, done_first) = animation.step_at(Duration::from_millis(50));
        assert!(!done_first);
        assert!(first > px(60.) && first < px(120.));
        let (second, done_second) = animation.step_at(Duration::from_millis(100));
        assert!(!done_second);
        assert!(second > px(0.) && second < first);
        let (final_step, done) = animation.step_at(SCROLL_ANIMATION_DURATION);
        assert!(done);
        assert!((f32::from(first + second + final_step) - 120.).abs() < 1e-3);
        assert_eq!(animation.remaining(), px(0.));
    }
}
