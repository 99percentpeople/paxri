//! A vertical overlay for pixel-based scroll views and line-based terminal history.
use super::Ui;
use gpui::{prelude::*, *};
use std::cell::Cell;

mod list;
mod mobile;
pub use list::{ListScrollArea, ListScrollHandle};

const TRACK_WIDTH: Pixels = px(12.);
const MIN_THUMB: Pixels = px(24.);

/// Visible extent, scrollable distance (content minus viewport), and distance from the top.
/// All three measurements use the same units, such as pixels or terminal rows.
#[derive(Clone, Copy)]
pub struct ScrollMetrics {
    viewport: f32,
    max_offset: f32,
    offset: f32,
}

impl ScrollMetrics {
    pub fn new(viewport: f32, max_offset: f32, offset: f32) -> Self {
        let max_offset = max_offset.max(0.);
        Self {
            viewport,
            max_offset,
            offset: offset.clamp(0., max_offset),
        }
    }

    pub(super) fn position(self) -> f32 {
        if self.max_offset > 0. {
            self.offset / self.max_offset
        } else {
            0.
        }
    }

    fn thumb(self, track: Pixels) -> Option<Thumb> {
        if self.viewport <= 0. || self.max_offset <= 0. || track <= px(0.) {
            return None;
        }
        let visible = self.viewport / (self.viewport + self.max_offset);
        let length = (track * visible).max(MIN_THUMB.min(track / 2.));
        let travel = track - length;
        (travel > px(0.)).then_some(Thumb {
            start: travel * (self.offset / self.max_offset),
            length,
            travel,
        })
    }

    fn page(self, forward: bool) -> f32 {
        let delta = if forward {
            self.viewport
        } else {
            -self.viewport
        };
        (self.offset + delta).clamp(0., self.max_offset)
    }
}

/// The view remains the owner of its scrolling position, including wheel or keyboard changes.
pub trait ScrollSource: Clone + 'static {
    fn metrics(&self, cx: &App) -> ScrollMetrics;
    /// Share the visible thumb hit area with native views covering this viewport.
    fn thumb_hit_bounds(&self, _: Option<Bounds<Pixels>>) {}
    fn scroll_to(&self, offset: f32, cx: &mut App);
    fn page_by(&self, forward: bool, _: &mut Window, cx: &mut App) {
        self.scroll_to(self.metrics(cx).page(forward), cx);
    }
    fn begin_drag(&self) {}
    fn end_drag(&self) {}
}

impl ScrollSource for ScrollHandle {
    fn metrics(&self, _: &App) -> ScrollMetrics {
        let overflow = self.max_offset().y;
        ScrollMetrics::new(
            self.bounds().size.height.into(),
            overflow.into(),
            (-self.offset().y).into(),
        )
    }

    fn page_by(&self, forward: bool, w: &mut Window, cx: &mut App) {
        let height = self.bounds().size.height;
        self.smooth_scroll_by(point(px(0.), if forward { -height } else { height }), w, cx);
    }

    fn begin_drag(&self) {
        self.cancel_scroll_animation();
    }

    fn scroll_to(&self, offset: f32, _: &mut App) {
        self.set_offset(point(self.offset().x, px(-offset)));
    }
}

/// A vertical viewport with a scrollbar outside the flow of its scrolling children.
#[derive(IntoElement)]
pub struct ScrollArea {
    id: ElementId,
    content: Div,
    handle: Option<ScrollHandle>,
}

impl ScrollArea {
    pub fn new(id: impl Into<ElementId>, content: Div) -> Self {
        Self {
            id: id.into(),
            content,
            handle: None,
        }
    }

    pub fn with_handle(mut self, handle: ScrollHandle) -> Self {
        self.handle = Some(handle);
        self
    }
}

impl ParentElement for ScrollArea {
    fn extend(&mut self, children: impl IntoIterator<Item = AnyElement>) {
        self.content.extend(children);
    }
}

impl RenderOnce for ScrollArea {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = self.id;
        let handle = self.handle.unwrap_or_else(|| {
            window
                .use_keyed_state((id.clone(), "handle"), cx, |_, _| ScrollHandle::new())
                .read(cx)
                .clone()
        });
        let viewport = self
            .content
            .id(id.clone())
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&handle)
            .smooth_scroll_wheel();
        #[cfg(target_os = "android")]
        let viewport = viewport.restrict_scroll_to_axis();
        div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(viewport)
            .child(Scrollbar::vertical((id, "bar"), handle))
    }
}

#[derive(Clone, Copy)]
struct Thumb {
    start: Pixels,
    length: Pixels,
    travel: Pixels,
}

impl Thumb {
    fn grab_at(self, y: Pixels) -> Option<f32> {
        (self.start..=self.start + self.length)
            .contains(&y)
            .then(|| (y - self.start) / self.length)
    }

    fn offset_at(self, y: Pixels, grab: f32, max_offset: f32) -> f32 {
        ((y - self.length * grab) / self.travel).clamp(0., 1.) * max_offset
    }
}

/// Place after the scrollable content in a relative container. It only receives hits on overflow.
/// For GPUI containers, pair `.track_scroll(&handle)` with `Scrollbar::vertical(id, handle.clone())`.
#[derive(IntoElement)]
pub struct Scrollbar<S: ScrollSource> {
    id: ElementId,
    source: S,
    color: Option<u32>,
}

impl<S: ScrollSource> Scrollbar<S> {
    pub fn vertical(id: impl Into<ElementId>, source: S) -> Self {
        Self {
            id: id.into(),
            source,
            color: None,
        }
    }

    pub fn color(mut self, rgb: u32) -> Self {
        self.color = Some(rgb);
        self
    }
}

impl<S: ScrollSource> RenderOnce for Scrollbar<S> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let thin = cfg!(target_os = "android");
        let indicator = thin.then(|| window.use_keyed_state((self.id.clone(), "fade"), cx, |_, _| mobile::Indicator::default()));
        let grab = window.use_keyed_state((self.id, "grab"), cx, |_, _| Cell::new(None::<f32>));
        let prepaint_grab = grab.clone();
        let colors = Ui::new(window, cx).colors;
        let thumb_color = self.color.unwrap_or(colors.muted_foreground);
        let source = self.source;
        let measure = source.clone();
        canvas(
            move |bounds, w, cx| {
                let metrics = measure.metrics(cx);
                let thumb = metrics.thumb(bounds.size.height);
                let alpha = indicator.as_ref().map_or(1., |indicator| {
                    indicator.update(cx, |state, cx| state.opacity(thumb.map(|_| metrics.position()), w, cx))
                });
                let Some(thumb) = thumb else {
                    measure.thumb_hit_bounds(None);
                    return None;
                };
                let thumb_bounds = Bounds::new(bounds.origin + point(px(0.), thumb.start),
                    size(bounds.size.width, thumb.length));
                let held = prepaint_grab.read(cx).get().is_some() && w.is_window_active();
                let visible = held || alpha > 0.;
                measure.thumb_hit_bounds(visible.then_some(thumb_bounds));
                let hit = if thin && w.uses_touch_pointer() {
                    if !visible { return None; }
                    thumb_bounds
                } else {
                    bounds
                };
                Some((thumb, w.insert_hitbox(hit, HitboxBehavior::BlockMouseExceptScroll), alpha))
            },
            move |bounds, measured, w, cx| {
                if !w.is_window_active() || measured.is_none() {
                    if grab.read(cx).take().is_some() {
                        source.end_drag();
                    }
                }
                let Some((thumb, hit, alpha)) = measured else { return };
                let hovered = hit.is_hovered(w);
                let active = (hovered && !w.uses_touch_pointer()) || grab.read(cx).get().is_some();
                let width = if thin { px(2.) } else if active { px(8.) } else { px(6.) };
                let x = if thin { bounds.size.width - width - px(1.) } else { (bounds.size.width - width) / 2. };
                let origin = bounds.origin + point(x, thumb.start);
                let color = Hsla::from(rgb(thumb_color)).opacity(if active { 1. } else { 0.65 * alpha });
                w.paint_quad(
                    fill(Bounds::new(origin, size(width, thumb.length)), color)
                        .corner_radii(width / 2.),
                );
                w.set_cursor_style(CursorStyle::Arrow, &hit);

                let owner = w.current_view();
                let down_hit = hit.clone();
                let down_source = source.clone();
                let down_grab = grab.clone();
                w.on_mouse_event(move |event: &MouseDownEvent, phase, w, cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !down_hit.is_hovered(w)
                    {
                        return;
                    }
                    let y = event.position.y - bounds.top();
                    let anchor = thumb.grab_at(y);
                    down_grab.read(cx).set(anchor);
                    if anchor.is_some() {
                        down_source.begin_drag();
                    } else {
                        down_source.page_by(y > thumb.start, w, cx);
                    }
                    w.prevent_default();
                    cx.stop_propagation();
                    cx.notify(owner);
                });

                // Read the current range on each event so resizes and incoming text are reflected mid-drag.
                let contact_source = source.clone();
                let move_source = source.clone();
                let up_source = source.clone();
                let seek = move |y: Pixels, anchor: f32, cx: &mut App| {
                    let metrics = source.metrics(cx);
                    if let Some(thumb) = metrics.thumb(bounds.size.height) {
                        source.scroll_to(
                            thumb.offset_at(y - bounds.top(), anchor, metrics.max_offset),
                            cx,
                        );
                    }
                };
                // Claim the thumb at contact start so the same drag in the content can pan.
                let contact_grab = grab.clone();
                let contact_seek = seek.clone();
                let contact_hit = hit.clone();
                w.on_mouse_event(move |event: &TouchDragEvent, phase, w, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    match event.phase {
                        TouchPhase::Started => {
                            if !contact_hit.is_hovered(w) || (thin && alpha == 0. && !active) {
                                return;
                            }
                            let Some(anchor) = thumb.grab_at(event.start_position.y - bounds.top()) else { return };
                            contact_source.begin_drag();
                            contact_grab.read(cx).set(Some(anchor));
                        }
                        TouchPhase::Moved | TouchPhase::Ended => {
                            let Some(anchor) = contact_grab.read(cx).get() else { return };
                            contact_seek(event.position.y, anchor, cx);
                            if event.phase == TouchPhase::Ended {
                                contact_grab.read(cx).set(None);
                                contact_source.end_drag();
                            }
                        }
                        TouchPhase::Cancelled => {
                            if contact_grab.read(cx).take().is_none() { return; }
                            contact_source.end_drag();
                        }
                    }
                    w.prevent_default();
                    cx.stop_propagation();
                    cx.notify(owner);
                });
                let move_grab = grab.clone();
                let move_seek = seek.clone();
                w.on_mouse_event(move |event: &MouseMoveEvent, phase, w, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if let Some(anchor) = move_grab.read(cx).get() {
                        if event.pressed_button == Some(MouseButton::Left) && w.is_window_active() {
                            move_seek(event.position.y, anchor, cx);
                            cx.stop_propagation();
                        } else {
                            move_grab.read(cx).set(None);
                            move_source.end_drag();
                        }
                        cx.notify(owner);
                    } else if hovered != hit.is_hovered(w) {
                        cx.notify(owner);
                    }
                });
                w.on_mouse_event(move |event: &MouseUpEvent, phase, w, cx| {
                    if phase == DispatchPhase::Capture
                        && event.button == MouseButton::Left
                        && let Some(anchor) = grab.read(cx).take()
                    {
                        if w.is_window_active() {
                            seek(event.position.y, anchor, cx);
                        }
                        up_source.end_drag();
                        cx.stop_propagation();
                        cx.notify(owner);
                    }
                });
            },
        )
        .absolute()
        .right_0()
        .top(px(2.))
        .bottom(px(2.))
        .w(if thin { px(20.) } else { TRACK_WIDTH })
    }
}

#[cfg(test)]
mod tests {
    use super::{MIN_THUMB, ScrollMetrics};
    use gpui::px;

    #[test]
    fn only_overflowing_views_have_a_thumb() {
        for (viewport, overflow, track) in [(100., 0., 100.), (0., 30., 100.), (20., 50., 0.)] {
            assert!(
                ScrollMetrics::new(viewport, overflow, 0.)
                    .thumb(px(track))
                    .is_none()
            );
        }
        let thumb = ScrollMetrics::new(25., 75., 50.).thumb(px(200.)).unwrap();
        assert_eq!(thumb.length, px(50.));
        assert_eq!(thumb.start, px(100.));
        assert_eq!(thumb.grab_at(px(110.)), Some(0.2));
        assert_eq!(thumb.grab_at(px(20.)), None);
        assert_eq!(thumb.offset_at(px(110.), 0.2, 75.), 50.);
    }

    #[test]
    fn minimum_thumb_still_reaches_both_ends_on_short_tracks() {
        let metrics = ScrollMetrics::new(20., 2000., 1600.);
        for track in [px(200.), px(20.)] {
            let thumb = metrics.thumb(track).unwrap();
            assert_eq!(thumb.length, MIN_THUMB.min(track / 2.));
            assert_eq!(thumb.offset_at(px(-50.), 0.5, 2000.), 0.);
            assert_eq!(thumb.offset_at(track + px(50.), 0.5, 2000.), 2000.);
        }
    }

    #[test]
    fn track_clicks_page_in_source_units_and_clamp_at_the_ends() {
        assert_eq!(ScrollMetrics::new(12., 100., 30.).page(false), 18.);
        assert_eq!(ScrollMetrics::new(12., 100., 95.).page(true), 100.);
        assert_eq!(ScrollMetrics::new(12., 100., 3.).page(false), 0.);
    }
}
