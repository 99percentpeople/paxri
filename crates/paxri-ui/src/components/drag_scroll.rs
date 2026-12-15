//! Frame-driven edge scrolling for draggable content in a GPUI scroll view.
use gpui::{Along, Axis, Bounds, Pixels, Point, ScrollHandle, Window, px};
use std::time::Instant;

const EDGE: Pixels = px(36.);

/// Keep one per scroll view. Call before computing the drop position on each
/// render, passing the window-relative pointer or `None` when not dragging.
#[derive(Default)]
pub struct DragScroll {
    last_frame: Option<Instant>,
}

impl DragScroll {
    pub fn update(
        &mut self,
        scroll: &ScrollHandle,
        axis: Axis,
        cursor: Option<Point<Pixels>>,
        window: &Window,
    ) {
        let offset = scroll.offset();
        if let Some(next) = self.step(
            scroll.bounds(),
            axis,
            cursor,
            offset.along(axis),
            scroll.max_offset().along(axis),
            Instant::now(),
        ) {
            scroll.set_offset(offset.apply_along(axis, |_| next));
            window.request_animation_frame();
        }
    }

    fn step(
        &mut self,
        viewport: Bounds<Pixels>,
        axis: Axis,
        cursor: Option<Point<Pixels>>,
        offset: Pixels,
        limit: Pixels,
        now: Instant,
    ) -> Option<Pixels> {
        let previous = self.last_frame.take();
        // Allow a slight overshoot onto controls beside the viewport.
        let cursor = cursor.filter(|p| viewport.dilate(EDGE).contains(p))?;
        let length = viewport.size.along(axis);
        let edge = EDGE.min(length / 3.);
        if edge <= px(0.) || limit <= px(0.) {
            return None;
        }
        let position = cursor.along(axis) - viewport.origin.along(axis);
        let proximity = |distance: Pixels| 1. - (distance / edge).clamp(0., 1.);
        let speed = match axis {
            Axis::Horizontal => 760.,
            Axis::Vertical => 460.,
        };
        let velocity = (proximity(position) - proximity(length - position)) * speed;
        // Cap the catch-up distance after a slow frame or suspended window.
        let seconds = previous.map_or(1. / 60., |t| now.saturating_duration_since(t).as_secs_f32());
        let next = (offset + px(velocity * seconds.min(0.05))).clamp(-limit, px(0.));
        if next == offset {
            return None;
        }
        self.last_frame = Some(now);
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, size};
    use std::time::Duration;

    #[test]
    fn accelerates_toward_either_edge_and_allows_a_small_overshoot() {
        let viewport = Bounds::new(point(px(70.), px(30.)), size(px(300.), px(120.)));
        let step = |axis, x, y| {
            DragScroll::default().step(
                viewport,
                axis,
                Some(point(px(x), px(y))),
                px(-100.),
                px(200.),
                Instant::now(),
            )
        };
        let horizontal = |x| step(Axis::Horizontal, x, 40.);
        assert!(horizontal(70.) > horizontal(92.) && horizontal(92.) > Some(px(-100.)));
        assert_eq!(horizontal(200.), None);
        assert!(horizontal(370.).unwrap() < px(-100.));
        assert_eq!(horizontal(376.), horizontal(370.));
        assert_eq!(horizontal(450.), None);
        let vertical = |y| step(Axis::Vertical, 80., y);
        assert!(vertical(30.).unwrap() > px(-100.));
        assert_eq!(vertical(90.), None);
        assert!(vertical(150.).unwrap() < px(-100.));
        assert_eq!(vertical(270.), None);
    }

    #[test]
    fn held_pointer_scrolls_by_time_and_stops_at_bounds_or_release() {
        let mut scroll = DragScroll::default();
        let now = Instant::now();
        let viewport = Bounds::new(Point::default(), size(px(100.), px(100.)));
        let cursor = Some(point(px(50.), px(100.)));
        let mut step = |ms, offset, p| {
            scroll.step(
                viewport,
                Axis::Vertical,
                p,
                px(offset),
                px(100.),
                now + Duration::from_millis(ms),
            )
        };
        let first = step(0, 0., cursor).unwrap();
        assert!(step(30, 0., cursor).unwrap() < first);
        assert_eq!(step(40, 0., None), None);
        assert_eq!(step(500, 0., cursor), Some(first));
        assert_eq!(step(1500, 0., cursor), Some(px(-23.)));
        assert_eq!(step(1520, -99., cursor), Some(px(-100.)));
        assert_eq!(step(1540, -100., cursor), None);
        assert_eq!(step(1560, 0., Some(point(px(50.), px(0.)))), None);
    }
}
