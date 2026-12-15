//! Tab movement in strip coordinates. Measured slots stay fixed for drag hit tests.
use super::{DockState, state::tab_axis};
use crate::components::Icon;
use gpui::{prelude::*, *};
use std::time::{Duration, Instant};

const SLIDE: Duration = Duration::from_millis(160);
const LIFT: Duration = Duration::from_millis(110);
const OPEN: Duration = Duration::from_millis(200);
const CLOSE: Duration = Duration::from_millis(170);

fn visibility(start: Instant, now: Instant, duration: Duration) -> f32 {
    let t = now.saturating_duration_since(start).div_duration_f32(duration).min(1.);
    t * t * (3. - 2. * t)
}

// A closing tab must not keep a terminal entity, focus handle or callbacks alive.
pub(super) struct ClosingTab {
    pub before: usize,
    pub size: Size<Pixels>,
    pub icon: Icon,
    pub label: SharedString,
    pub selected: bool,
    pub opacity: f32,
    pub started: Instant,
}

impl ClosingTab {
    pub fn remaining(&self, now: Instant) -> f32 {
        1. - visibility(self.started, now, CLOSE)
    }
}

fn progress(start: Instant, now: Instant, duration: Duration) -> f32 {
    let t = now
        .saturating_duration_since(start)
        .div_duration_f32(duration)
        .min(1.);
    1. - (1. - t).powi(3)
}

struct Slide {
    from: Pixels,
    to: Pixels,
    started: Instant,
}

impl Slide {
    fn at(&self, now: Instant) -> Pixels {
        self.to + (self.from - self.to) * (1. - progress(self.started, now, SLIDE))
    }

    fn retarget(&mut self, to: Pixels, now: Instant) -> Pixels {
        let current = self.at(now);
        if self.to != to {
            *self = Self {
                from: current,
                to,
                started: now,
            };
        }
        current
    }
}

struct Floating<K> {
    key: K,
    picked_up: Instant,
    position: Pixels,
    landing: Option<Slide>,
}

pub(super) struct Motion<K> {
    floating: Option<Floating<K>>,
    slides: Vec<(K, Slide)>,
    indent: Option<Slide>,
    opening: Vec<(K, Instant)>,
    pub closing: Vec<ClosingTab>,
}

impl<K> Default for Motion<K> {
    fn default() -> Self {
        Self {
            floating: None,
            slides: Vec::new(),
            indent: None,
            opening: Vec::new(),
            closing: Vec::new(),
        }
    }
}

impl<K: PartialEq> Motion<K> {
    pub(super) fn floating(&self) -> Option<&K> {
        self.floating.as_ref().map(|f| &f.key)
    }

    pub(super) fn forget(&mut self, key: &K) {
        if self.floating() == Some(key) {
            self.floating = None;
        }
        self.slides.retain(|(page, _)| page != key);
        self.opening.retain(|(page, _)| page != key);
    }

    pub(super) fn open(&mut self, key: K, now: Instant) {
        self.opening.push((key, now));
    }

    pub(super) fn opening(&self, key: &K, now: Instant) -> Option<f32> {
        self.opening.iter().find(|(page, _)| page == key)
            .map(|(_, start)| visibility(*start, now, OPEN))
    }

    pub(super) fn close(&mut self, tab: ClosingTab) {
        // Count live tabs before each snapshot. Multiple closes can overlap.
        let index = self.closing.partition_point(|item| item.before <= tab.before);
        for item in &mut self.closing[index..] {
            item.before -= 1;
        }
        self.closing.insert(index, tab);
    }

    pub(super) fn advance_tabs(&mut self, now: Instant, dragging: bool) -> bool {
        if dragging {
            // Reordering uses one stable measured slot per live tab.
            self.opening.clear();
            self.closing.clear();
        }
        self.opening.retain(|(_, start)| now.saturating_duration_since(*start) < OPEN);
        self.closing.retain(|tab| tab.remaining(now) > 0.);
        !self.opening.is_empty() || !self.closing.is_empty()
    }

    pub(super) fn begin_frame(&mut self, dragging: bool, reduced: bool) -> bool {
        if reduced {
            *self = Self::default();
            return false;
        }
        dragging || self.floating.is_some() || !self.slides.is_empty()
    }

    // A detached window has a single tab with a temporary leading margin.
    // Shrink that margin itself so the strip never clips the returning tab.
    pub(super) fn indent(&mut self, target: Pixels, now: Instant) -> Pixels {
        if target > px(0.) {
            self.indent = Some(Slide {
                from: target,
                to: target,
                started: now,
            });
            return target;
        }
        let Some(slide) = &mut self.indent else {
            return target;
        };
        let value = slide.retarget(target, now);
        if value == target {
            self.indent = None;
        }
        value
    }

    // Remember completed shifts while dragging. The reference slots are still
    // in their original order until release, including when the pointer reverses.
    fn offset(
        &mut self,
        key: K,
        original: Pixels,
        target: Pixels,
        now: Instant,
        dragging: bool,
    ) -> Pixels {
        if let Some(index) = self.slides.iter().position(|(page, _)| *page == key) {
            let value = self.slides[index].1.retarget(target, now);
            if !dragging && value == target {
                self.slides.swap_remove(index);
            }
            return value - target;
        }
        if original != target {
            self.slides.push((
                key,
                Slide {
                    from: original,
                    to: target,
                    started: now,
                },
            ));
        }
        original - target
    }

    // Keep the floating face above neighbouring tabs until it reaches the
    // measured destination. A cancelled drag simply has a different destination.
    pub(super) fn preview(
        &mut self,
        key: K,
        position: Pixels,
        held: bool,
        now: Instant,
    ) -> (Pixels, f32, bool) {
        if held {
            self.slides.retain(|(page, _)| page != &key);
            if self.floating() != Some(&key) {
                self.floating = Some(Floating {
                    key,
                    picked_up: now,
                    position,
                    landing: None,
                });
            }
        }
        let Some(face) = &mut self.floating else {
            return (position, 0., false);
        };
        if held {
            face.position = position;
            face.landing = None;
            let lift = progress(face.picked_up, now, LIFT);
            return (position, lift, lift < 1.);
        }
        let slide = face.landing.get_or_insert(Slide {
            from: face.position,
            to: position,
            started: now,
        });
        let current = slide.retarget(position, now);
        let lift = progress(face.picked_up, slide.started, LIFT)
            * (1. - progress(slide.started, now, SLIDE));
        if lift == 0. && current == position {
            self.floating = None;
        }
        // One last frame replaces the preview with the interactive tab.
        (current, lift, true)
    }
}

/// Translate the face and its hit targets without changing the layout ID
/// used by the scroll handle for measuring, revealing and reordering tabs.
pub(super) struct SlidingTab<K: 'static> {
    pub state: Entity<DockState<K>>,
    pub key: K,
    pub index: usize,
    pub child: AnyElement,
    pub dragging: bool,
    pub now: Instant,
}

impl<K: Clone + PartialEq + 'static> IntoElement for SlidingTab<K> {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl<K: Clone + PartialEq + 'static> Element for SlidingTab<K> {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        w: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(w, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        w: &mut Window,
        cx: &mut App,
    ) {
        let delta = self.state.update(cx, |dock, _| {
            let axis = tab_axis(dock.placement());
            let target = dock
                .scroll
                .bounds_for_item(self.index)
                .map_or(bounds.origin - dock.scroll.offset(), |slot| slot.origin)
                .along(axis);
            let original = dock
                .tabs
                .iter()
                .find(|(key, _)| key == &self.key)
                .map_or(target, |(_, slot)| slot.origin.along(axis));
            let distance =
                dock.motion
                    .offset(self.key.clone(), original, target, self.now, self.dragging);
            if distance != px(0.) {
                w.request_animation_frame();
            }
            point(px(0.), px(0.)).apply_along(axis, |_| w.pixel_snap(distance))
        });
        w.with_element_offset(delta, |w| self.child.prepaint(w, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        w: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(w, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::{CLOSE, ClosingTab, Icon, Instant, LIFT, Motion, OPEN, SLIDE, px, size};

    fn closing(before: usize, label: &'static str, started: Instant) -> ClosingTab {
        ClosingTab {
            before,
            label: label.into(),
            icon: Icon::Terminal,
            selected: true,
            size: size(px(140.), px(32.)),
            opacity: 1.,
            started,
        }
    }

    #[test]
    fn opening_and_closing_finish_without_retaining_the_removed_key() {
        let start = Instant::now();
        let mut motion = Motion::default();
        motion.open(1, start);
        assert_eq!(motion.opening(&1, start), Some(0.));
        let middle = start + OPEN / 2;
        assert_eq!(motion.opening(&1, middle), Some(0.5));
        motion.close(closing(1, "first", middle));
        motion.forget(&1);
        assert!(motion.opening(&1, middle).is_none());
        assert_eq!(motion.closing[0].remaining(middle + CLOSE / 2), 0.5);
        assert!(!motion.advance_tabs(middle + CLOSE, false));
        motion.open(2, start);
        assert!(!motion.advance_tabs(start + OPEN, false));
    }

    #[test]
    fn overlapping_closes_keep_the_original_order_and_expire_independently() {
        let start = Instant::now();
        let middle = start + CLOSE / 2;
        let mut motion = Motion::<u8>::default();
        motion.close(closing(2, "C", start));
        motion.close(closing(1, "B", middle));
        motion.close(closing(1, "D", middle));
        let order = |motion: &Motion<u8>| motion.closing.iter()
            .map(|tab| (tab.before, tab.label.to_string())).collect::<Vec<_>>();
        assert_eq!(order(&motion), [(1, "B".into()), (1, "C".into()), (1, "D".into())]);
        assert!(motion.advance_tabs(start + CLOSE, false));
        assert_eq!(order(&motion), [(1, "B".into()), (1, "D".into())]);
        assert!(!motion.advance_tabs(middle + CLOSE, false));
    }

    #[test]
    fn dragging_or_reducing_motion_settles_the_strip_immediately() {
        let now = Instant::now();
        for reduced in [true, false] {
            let mut motion = Motion::default();
            motion.open(1, now);
            motion.close(closing(0, "other", now));
            motion.begin_frame(!reduced, reduced);
            assert!(!motion.advance_tabs(now, !reduced));
            assert!(motion.opening.is_empty() && motion.closing.is_empty());
        }
    }

    #[test]
    fn neighbours_reverse_from_the_visible_position_without_restarting() {
        let mut motion = Motion::default();
        let start = Instant::now();
        let original = px(140.);
        let shifted = px(4.);
        let offset = |m: &mut Motion<_>, target, now, held| {
            target + m.offset("other", original, target, now, held)
        };
        assert_eq!(offset(&mut motion, shifted, start, true), original);
        let middle = start + SLIDE / 2;
        let visible = offset(&mut motion, shifted, middle, true);
        assert!(shifted < visible && visible < original);
        assert_eq!(offset(&mut motion, original, middle, true), visible);
        assert_eq!(
            offset(&mut motion, original, middle + SLIDE, false),
            original
        );
        assert!(!motion.begin_frame(false, false));
    }

    #[test]
    fn completed_shift_is_stable_while_held_then_returns_on_cancel() {
        let mut motion = Motion::default();
        let start = Instant::now();
        let mut shift =
            |t, target, held| motion.offset(1, px(40.), target, start + SLIDE * t, held);
        assert_eq!(shift(0, px(4.), true), px(36.));
        assert_eq!(shift(1, px(4.), true), px(0.));
        assert_eq!(shift(2, px(4.), true), px(0.));
        assert_eq!(shift(3, px(40.), false), px(-36.));
        assert_eq!(shift(4, px(40.), false), px(0.));
        assert!(motion.slides.is_empty());
    }

    #[test]
    fn release_and_cancel_land_from_the_last_pointer_position() {
        for target in [px(4.), px(164.)] {
            let mut motion = Motion::default();
            let start = Instant::now();
            let release = start + LIFT;
            motion.preview(1, px(4.), true, start);
            assert_eq!(
                motion.preview(1, px(132.), true, release),
                (px(132.), 1., false)
            );
            assert_eq!(
                motion.preview(1, target, false, release),
                (px(132.), 1., true)
            );
            let (x, lift, _) = motion.preview(1, target, false, release + SLIDE / 2);
            assert!((x - target).abs() < (px(132.) - target).abs() && x != target);
            assert!(0. < lift && lift < 1.);
            assert_eq!(
                motion.preview(1, target, false, release + SLIDE),
                (target, 0., true)
            );
            assert!(motion.floating().is_none());
            assert!(!motion.begin_frame(false, false));
        }
    }

    #[test]
    fn detached_indent_resets_once_and_reduced_motion_clears_pending_frames() {
        let mut motion = Motion::default();
        let start = Instant::now();
        assert_eq!(motion.indent(px(180.), start), px(180.));
        assert_eq!(motion.indent(px(0.), start), px(180.));
        let middle = motion.indent(px(0.), start + SLIDE / 2);
        assert!(middle > px(0.) && middle < px(180.));
        assert_eq!(motion.indent(px(0.), start + SLIDE), px(0.));
        assert!(motion.indent.is_none());
        motion.preview(1, px(135.), true, start);
        motion.offset(2, px(180.), px(4.), start, true);
        assert!(!motion.begin_frame(true, true));
        assert!(motion.floating().is_none());
        assert!(motion.slides.is_empty());
    }
}
