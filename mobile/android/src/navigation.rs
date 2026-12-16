use super::*;
use paxri_pages::{devices, network::{NetworkPage, NetworkTab}};
use paxri_ui::components::{ButtonVariant::Ghost, Icon, heading, single_line};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const DRAWER_TRANSITION_SECS: f32 = 0.24;
const ROUTE_SLIDE_SECS: f32 = 0.25;
const ROUTE_FADE_SECS: f32 = 0.16;
const MIN_SETTLE_SECS: f32 = 0.09;
const MAX_SETTLE_SECS: f32 = 0.26;
/// Horizontal release speed (logical px/s) that commits a drag in the fling direction.
const FLING_VELOCITY_PX_PER_SEC: f32 = 380.;
/// Hysteresis threshold for slow releases without a fling.
const OPEN_COMMIT_FRACTION: f32 = 0.35;
const CLOSE_COMMIT_FRACTION: f32 = 0.65;
const BACK_COMMIT_FRACTION: f32 = 0.35;
/// Only a portion of back-gesture travel is shown before the return is committed.
const BACK_PREVIEW_TRAVEL: f32 = 0.25;
/// Underlying page parallax and scrim intensity during horizontal route slides.
pub(super) const ROUTE_PARALLAX: f32 = 0.28;
pub(super) const ROUTE_SCRIM_ALPHA: f32 = 0.35;
/// A pause longer than this before lifting cancels release fling velocity.
const VELOCITY_STOPPED_GAP: Duration = Duration::from_millis(50);
const VELOCITY_WINDOW: Duration = Duration::from_millis(100);
const MAX_VELOCITY_SAMPLES: usize = 12;

struct HorizontalDrag {
    anchor_x: f32,
    start_fraction: f32,
    width: f32,
    fraction: f32,
    samples: VecDeque<(Instant, f32)>,
}

impl HorizontalDrag {
    fn new(x: f32, start_fraction: f32, width: f32, now: Instant) -> Self {
        let mut samples = VecDeque::with_capacity(MAX_VELOCITY_SAMPLES);
        samples.push_back((now, x));
        Self {
            anchor_x: x,
            start_fraction,
            width,
            fraction: start_fraction,
            samples,
        }
    }

    fn update(&mut self, x: f32, now: Instant) -> bool {
        self.record_sample(x, now);
        let raw = self.start_fraction + (x - self.anchor_x) / self.width;
        let next = if raw <= 0. {
            // Re-anchor at the edge so reversing direction responds immediately.
            self.anchor_x = x;
            self.start_fraction = 0.;
            0.
        } else if raw >= 1. {
            self.anchor_x = x;
            self.start_fraction = 1.;
            1.
        } else {
            raw
        };
        let changed = (next - self.fraction).abs() > 1e-4;
        self.fraction = next;
        changed
    }

    fn record_sample(&mut self, x: f32, now: Instant) {
        self.samples.push_back((now, x));
        while self.samples.len() > MAX_VELOCITY_SAMPLES {
            self.samples.pop_front();
        }
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|(t, _)| now.saturating_duration_since(*t) > VELOCITY_WINDOW)
        {
            self.samples.pop_front();
        }
    }

    fn release_velocity(&self, release_x: f32, now: Instant) -> f32 {
        let Some(&(last_t, last_x)) = self.samples.back() else {
            return 0.;
        };
        if now.saturating_duration_since(last_t) > VELOCITY_STOPPED_GAP {
            return 0.;
        }
        if self.samples.len() == 1 {
            let dt = now.saturating_duration_since(last_t).as_secs_f32();
            return if dt >= 0.004 {
                (release_x - last_x) / dt
            } else {
                0.
            };
        }
        let first = self
            .samples
            .iter()
            .find(|(t, _)| now.saturating_duration_since(*t) <= VELOCITY_WINDOW)
            .copied()
            .unwrap_or((last_t, last_x));
        let dt = last_t.saturating_duration_since(first.0).as_secs_f32();
        if dt < 0.004 {
            return 0.;
        }
        (last_x - first.1) / dt
    }
}

fn settle_duration(base_secs: f32, distance: f32, width: f32, toward_velocity: f32) -> f32 {
    let base = (base_secs * distance.sqrt()).clamp(MIN_SETTLE_SECS, MAX_SETTLE_SECS);
    if toward_velocity > 200. && width > 1. {
        let remaining_px = distance * width;
        (2.5 * remaining_px / toward_velocity).clamp(MIN_SETTLE_SECS, base)
    } else {
        base
    }
}

struct DrawerTransition {
    start: Option<Instant>,
    from: f32,
    duration: f32,
}

#[derive(Default)]
pub(super) struct Drawer {
    pub(super) open: bool,
    transition: Option<DrawerTransition>,
    drag: Option<HorizontalDrag>,
    predictive: Option<f32>,
}

impl Drawer {
    pub(super) fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub(super) fn is_predictive(&self) -> bool {
        self.predictive.is_some()
    }

    pub(super) fn is_visible(&self, position: f32) -> bool {
        self.open || self.drag.is_some() || self.predictive.is_some() || position > 0.
    }

    pub(super) fn is_active(&self) -> bool {
        self.open
            || self.drag.is_some()
            || self.predictive.is_some()
            || self.transition.is_some()
    }

    fn fraction_at(&self, now: Instant) -> f32 {
        if let Some(drag) = &self.drag {
            return drag.fraction;
        }
        if let Some(fraction) = self.predictive {
            return fraction;
        }
        let target = if self.open { 1. } else { 0. };
        let Some(transition) = &self.transition else {
            return target;
        };
        let Some(start) = transition.start else {
            return transition.from;
        };
        let elapsed = now.saturating_duration_since(start).as_secs_f32();
        let remaining = (1. - elapsed / transition.duration).clamp(0., 1.);
        target + (transition.from - target) * remaining.powi(3)
    }

    pub(super) fn set_open(&mut self, open: bool) {
        self.set_open_at(open, Instant::now());
    }

    fn set_open_at(&mut self, open: bool, now: Instant) {
        let from_motion = self.drag.is_some() || self.predictive.is_some();
        let from = self.fraction_at(now);
        self.drag = None;
        self.predictive = None;
        let target = if open { 1. } else { 0. };
        self.open = open;
        let distance = (target - from).abs();
        if distance <= 1e-4 {
            self.transition = None;
            return;
        }
        let duration = (DRAWER_TRANSITION_SECS * distance.sqrt())
            .clamp(MIN_SETTLE_SECS, DRAWER_TRANSITION_SECS);
        self.transition = Some(DrawerTransition {
            // Defer clock start until the first painted frame when starting from rest
            // so initial glyph/SVG uploads do not eat into the transition timeline.
            start: from_motion.then_some(now),
            from,
            duration,
        });
    }

    pub(super) fn begin_predictive_back(&mut self) -> bool {
        if !self.open {
            return false;
        }
        self.drag = None;
        self.transition = None;
        self.predictive = Some(1.);
        true
    }

    pub(super) fn update_predictive_back(&mut self, progress: f32) -> bool {
        let Some(current) = self.predictive.as_mut() else {
            return false;
        };
        let next = 1. - progress.clamp(0., 1.) * BACK_PREVIEW_TRAVEL;
        let changed = (next - *current).abs() > 1e-4;
        *current = next;
        changed
    }

    pub(super) fn finish_motion(&mut self) {
        *self = Self { open: self.open, ..Default::default() };
    }

    pub(super) fn cancel_predictive_back(&mut self) -> bool {
        let Some(from) = self.predictive.take() else {
            return false;
        };
        let now = Instant::now();
        let target = if self.open { 1. } else { 0. };
        let distance = (target - from).abs();
        if distance > 1e-4 {
            let duration = (DRAWER_TRANSITION_SECS * distance.sqrt())
                .clamp(MIN_SETTLE_SECS, DRAWER_TRANSITION_SECS);
            self.transition = Some(DrawerTransition {
                start: Some(now),
                from,
                duration,
            });
        } else {
            self.transition = None;
        }
        true
    }

    pub(super) fn begin_drag(&mut self, x: f32, width: f32, reduce_motion: bool) {
        self.begin_drag_at(x, width, reduce_motion, Instant::now());
    }

    fn begin_drag_at(&mut self, x: f32, width: f32, reduce_motion: bool, now: Instant) {
        if width <= 1. {
            return;
        }
        let start_fraction = self.take_drag_position(reduce_motion, now);
        self.drag = Some(HorizontalDrag::new(x, start_fraction, width, now));
    }

    // Input takes over at the displayed position. Only rendering may schedule animation frames.
    fn take_drag_position(&mut self, reduce_motion: bool, now: Instant) -> f32 {
        let position = if reduce_motion {
            if self.open { 1. } else { 0. }
        } else {
            self.fraction_at(now)
        };
        self.finish_motion();
        position
    }

    pub(super) fn update_drag(&mut self, x: f32) -> bool {
        self.update_drag_at(x, Instant::now())
    }

    fn update_drag_at(&mut self, x: f32, now: Instant) -> bool {
        self.drag
            .as_mut()
            .is_some_and(|drag| drag.update(x, now))
    }

    pub(super) fn end_drag(&mut self, x: f32, cancelled: bool) -> bool {
        self.end_drag_at(x, cancelled, Instant::now())
    }

    fn end_drag_at(&mut self, x: f32, cancelled: bool, now: Instant) -> bool {
        let Some(mut drag) = self.drag.take() else {
            return false;
        };
        let velocity = drag.release_velocity(x, now);
        drag.update(x, now);
        self.settle_drag(drag.fraction, drag.width, velocity, cancelled, now);
        true
    }

    fn settle_drag(
        &mut self,
        fraction: f32,
        width: f32,
        velocity: f32,
        cancelled: bool,
        now: Instant,
    ) {
        let target_open = if cancelled {
            self.open
        } else if velocity >= FLING_VELOCITY_PX_PER_SEC {
            true
        } else if velocity <= -FLING_VELOCITY_PX_PER_SEC {
            false
        } else if self.open {
            fraction > CLOSE_COMMIT_FRACTION
        } else {
            fraction >= OPEN_COMMIT_FRACTION
        };
        self.open = target_open;
        let target = if target_open { 1. } else { 0. };
        let distance = (target - fraction).abs();
        if distance <= 1e-4 {
            self.transition = None;
            return;
        }
        let toward_velocity = if target_open { velocity } else { -velocity };
        let duration = settle_duration(DRAWER_TRANSITION_SECS, distance, width, toward_velocity);
        self.transition = Some(DrawerTransition {
            start: Some(now),
            from: fraction,
            duration,
        });
    }

    pub(super) fn render_position(&mut self, window: &Window, cx: &App) -> f32 {
        if let Some(drag) = &self.drag {
            return drag.fraction;
        }
        let target = if self.open { 1. } else { 0. };
        if cx.reduce_motion() {
            self.transition = None;
            return target;
        }
        if let Some(fraction) = self.predictive {
            return fraction;
        }
        let now = Instant::now();
        if let Some(transition) = &mut self.transition
            && transition.start.is_none()
        {
            transition.start = Some(now);
        }
        let position = self.fraction_at(now);
        if (position - target).abs() > 1e-4 {
            window.request_animation_frame();
            position
        } else {
            self.transition = None;
            target
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RouteKind {
    Push,
    Pop,
    CrossFade,
}

pub(super) struct RouteFrame {
    pub(super) under: Page,
    pub(super) over: Page,
    pub(super) kind: RouteKind,
    pub(super) progress: f32,
    pub(super) active_is_over: bool,
    pub(super) interactive_over: bool,
}

struct RouteAnimation {
    from: Page,
    kind: RouteKind,
    start: Option<Instant>,
    start_progress: f32,
    duration: f32,
}

struct BackGesture {
    target: Page,
    progress: f32,
    drag: Option<HorizontalDrag>,
}

struct BackCancel {
    target: Page,
    start: Instant,
    from: f32,
    duration: f32,
}

#[derive(Default)]
enum RouteState {
    #[default]
    Idle,
    Animating(RouteAnimation),
    BackGesture(BackGesture),
    BackCancelling(BackCancel),
}

#[derive(Default)]
pub(super) struct Router {
    state: RouteState,
}

/// Each control has its own reversible clock, independent of the horizontal drag.
pub(super) struct ControlMotion<T> {
    pub(super) items: Vec<MovingControl<T>>,
    sampled: Option<Instant>,
    next_id: usize,
}

pub(super) struct MovingControl<T> {
    pub(super) id: usize,
    pub(super) control: T,
    phase: f32,
    opening: bool,
}

impl<T> MovingControl<T> {
    pub(super) fn amount(&self) -> f32 {
        self.phase * self.phase * (3. - 2. * self.phase)
    }
}

impl<T: PartialEq> ControlMotion<T> {
    pub(super) fn new() -> Self {
        Self { items: Vec::new(), sampled: None, next_id: 0 }
    }

    pub(super) fn shown(control: T) -> Self {
        Self {
            items: vec![MovingControl { id: 0, control, phase: 1., opening: true }],
            sampled: None,
            next_id: 1,
        }
    }

    pub(super) fn update(&mut self, target: Option<T>, window: &Window, cx: &App) {
        let now = Instant::now();
        let step = self.sampled.replace(now).map_or(0., |last| now.duration_since(last).as_secs_f32() / 0.18);
        let immediate = cx.reduce_motion();
        for item in &mut self.items {
            // Sample the old direction first so a reversal starts at the displayed size.
            item.phase = (item.phase + if item.opening { step } else { -step }).clamp(0., 1.);
            item.opening = target.as_ref() == Some(&item.control);
            if immediate {
                item.phase = if item.opening { 1. } else { 0. };
            }
        }
        self.items.retain(|item| item.opening || item.phase > 0.);
        if let Some(control) = target
            && !self.items.iter().any(|item| item.opening)
        {
            self.items.push(MovingControl {
                id: self.next_id,
                control,
                phase: if immediate { 1. } else { 0. },
                opening: true,
            });
            self.next_id += 1;
        }
        if self.items.iter().any(|item| !item.opening || item.phase < 1.) {
            window.request_animation_frame();
        }
    }
}

impl Page {
    fn depth(&self) -> u8 {
        match self {
            Page::Devices
            | Page::Sessions(None)
            | Page::Forwards(None)
            | Page::Network
            | Page::Settings => 0,
            Page::Peer(_) | Page::ForwardEdit { scope: None, .. } => 1,
            Page::TermuxGuide { .. }
            | Page::SettingsCategory(
                keybar::SECTION | paxri_pages::settings::catalog::SHORTCUTS | paxri_pages::settings::catalog::SHELL_EDITOR,
            ) => 2,
            Page::SettingsCategory(_) => 1,
            Page::Sessions(Some(_)) | Page::Forwards(Some(_)) => 2,
            Page::ForwardEdit { scope: Some(_), .. } => 3,
            Page::Terminal(_) => 4,
        }
    }
}

impl Router {
    pub(super) fn back_preview_target(&self) -> Option<&Page> {
        match &self.state {
            RouteState::BackGesture(gesture) => Some(&gesture.target),
            _ => None,
        }
    }

    pub(super) fn is_active(&self) -> bool {
        !matches!(self.state, RouteState::Idle)
    }

    pub(super) fn is_dragging(&self) -> bool {
        matches!(self.state, RouteState::BackGesture(BackGesture { drag: Some(_), .. }))
    }

    pub(super) fn is_predictive(&self) -> bool {
        matches!(self.state, RouteState::BackGesture(BackGesture { drag: None, .. }))
    }

    pub(super) fn is_cancelling_back(&self) -> bool {
        matches!(self.state, RouteState::BackCancelling(_))
    }

    pub(super) fn references(&self, target: &Page) -> bool {
        match &self.state {
            RouteState::Idle => false,
            RouteState::Animating(anim) => anim.from == *target,
            RouteState::BackGesture(gesture) => gesture.target == *target,
            RouteState::BackCancelling(cancel) => cancel.target == *target,
        }
    }

    pub(super) fn clear(&mut self) {
        self.state = RouteState::Idle;
    }

    /// Starts a transition when navigating from `from` to `to`.
    /// If an interactive back gesture was already targeting `to`, hands off smoothly from its current progress.
    pub(super) fn transition(&mut self, from: Page, to: &Page, explicit_back: bool) {
        self.transition_at(from, to, explicit_back, 0., 0., Instant::now());
    }

    fn transition_at(
        &mut self,
        from: Page,
        to: &Page,
        explicit_back: bool,
        velocity: f32,
        width: f32,
        now: Instant,
    ) {
        if from == *to {
            self.state = RouteState::Idle;
            return;
        }
        let gesture_progress = match &self.state {
            RouteState::BackGesture(gesture) if gesture.target == *to => Some(gesture.progress),
            RouteState::BackCancelling(cancel) if cancel.target == *to => {
                let elapsed = now.saturating_duration_since(cancel.start).as_secs_f32();
                let t = (elapsed / cancel.duration).clamp(0., 1.);
                Some(cancel.from * (1. - t).powi(3))
            }
            _ => None,
        };
        if let Some(start_progress) = gesture_progress {
            let remaining = (1. - start_progress).clamp(0., 1.);
            if remaining <= 1e-4 {
                self.state = RouteState::Idle;
                return;
            }
            let duration = settle_duration(ROUTE_SLIDE_SECS, remaining, width, velocity);
            self.state = RouteState::Animating(RouteAnimation {
                from,
                kind: RouteKind::Pop,
                start: Some(now),
                start_progress,
                duration,
            });
            return;
        }
        let from_depth = from.depth();
        let to_depth = to.depth();
        let kind = if explicit_back {
            RouteKind::Pop
        } else if to_depth > from_depth || matches!(
            (&from, to),
            (Page::Peer(_), Page::Network | Page::SettingsCategory(paxri_pages::settings::catalog::PERMISSIONS))
        ) {
            // Links from device details return to that device.
            RouteKind::Push
        } else if to_depth < from_depth {
            RouteKind::Pop
        } else {
            RouteKind::CrossFade
        };
        let duration = match kind {
            RouteKind::CrossFade => ROUTE_FADE_SECS,
            RouteKind::Push | RouteKind::Pop => ROUTE_SLIDE_SECS,
        };
        self.state = RouteState::Animating(RouteAnimation {
            from,
            kind,
            start: None,
            start_progress: 0.,
            duration,
        });
    }

    pub(super) fn begin_predictive_back(&mut self, target: Page) {
        self.state = RouteState::BackGesture(BackGesture {
            target,
            progress: 0.,
            drag: None,
        });
    }

    pub(super) fn update_predictive_back(&mut self, progress: f32) -> bool {
        let RouteState::BackGesture(gesture) = &mut self.state else {
            return false;
        };
        if gesture.drag.is_some() {
            return false;
        }
        let next = progress.clamp(0., 1.) * BACK_PREVIEW_TRAVEL;
        let changed = (next - gesture.progress).abs() > 1e-4;
        gesture.progress = next;
        changed
    }

    pub(super) fn cancel_predictive_back(&mut self) -> bool {
        self.cancel_back_at(Instant::now())
    }

    fn cancel_back_at(&mut self, now: Instant) -> bool {
        let state = std::mem::replace(&mut self.state, RouteState::Idle);
        match state {
            RouteState::BackGesture(gesture) => {
                if gesture.progress > 1e-4 {
                    let duration = (ROUTE_SLIDE_SECS * gesture.progress.sqrt())
                        .clamp(MIN_SETTLE_SECS, MAX_SETTLE_SECS);
                    self.state = RouteState::BackCancelling(BackCancel {
                        target: gesture.target,
                        start: now,
                        from: gesture.progress,
                        duration,
                    });
                }
                true
            }
            other => {
                self.state = other;
                false
            }
        }
    }

    pub(super) fn begin_back_drag(&mut self, target: Page, x: f32, width: f32) {
        self.begin_back_drag_at(target, x, width, Instant::now());
    }

    fn begin_back_drag_at(&mut self, target: Page, x: f32, width: f32, now: Instant) {
        if width <= 1. {
            return;
        }
        let start_fraction = match &self.state {
            RouteState::BackCancelling(cancel) if cancel.target == target => {
                let elapsed = now.saturating_duration_since(cancel.start).as_secs_f32();
                let t = (elapsed / cancel.duration).clamp(0., 1.);
                cancel.from * (1. - t).powi(3)
            }
            _ => 0.,
        };
        self.state = RouteState::BackGesture(BackGesture {
            target,
            progress: start_fraction,
            drag: Some(HorizontalDrag::new(x, start_fraction / BACK_PREVIEW_TRAVEL, width, now)),
        });
    }

    pub(super) fn update_back_drag(&mut self, x: f32) -> bool {
        self.update_back_drag_at(x, Instant::now())
    }

    fn update_back_drag_at(&mut self, x: f32, now: Instant) -> bool {
        let RouteState::BackGesture(gesture) = &mut self.state else {
            return false;
        };
        let Some(drag) = gesture.drag.as_mut() else {
            return false;
        };
        let changed = drag.update(x, now);
        gesture.progress = drag.fraction * BACK_PREVIEW_TRAVEL;
        changed
    }

    /// Completes an in-page horizontal swipe-back drag.
    /// Returns `Some((target, velocity, width))` if the swipe committed back navigation.
    pub(super) fn end_back_drag(
        &mut self,
        x: f32,
        cancelled: bool,
    ) -> Option<Result<(Page, f32, f32), ()>> {
        self.end_back_drag_at(x, cancelled, Instant::now())
    }

    fn end_back_drag_at(
        &mut self,
        x: f32,
        cancelled: bool,
        now: Instant,
    ) -> Option<Result<(Page, f32, f32), ()>> {
        let RouteState::BackGesture(gesture) = &mut self.state else {
            return None;
        };
        let drag = gesture.drag.as_mut()?;
        let velocity = drag.release_velocity(x, now);
        drag.update(x, now);
        gesture.progress = drag.fraction * BACK_PREVIEW_TRAVEL;
        let width = drag.width;
        let commit = !cancelled
            && (velocity >= FLING_VELOCITY_PX_PER_SEC
                || (velocity > -FLING_VELOCITY_PX_PER_SEC
                    && drag.fraction >= BACK_COMMIT_FRACTION));
        if commit {
            let target = gesture.target.clone();
            Some(Ok((target, velocity * BACK_PREVIEW_TRAVEL, width)))
        } else {
            self.cancel_back_at(now);
            Some(Err(()))
        }
    }

    pub(super) fn commit_back_drag(&mut self, from: Page, to: &Page, velocity: f32, width: f32) {
        self.transition_at(from, to, true, velocity, width, Instant::now());
    }

    pub(super) fn frame(
        &mut self,
        current: &Page,
        window: &Window,
        cx: &App,
    ) -> Option<RouteFrame> {
        let reduce_motion = cx.reduce_motion();
        let now = Instant::now();
        match &mut self.state {
            RouteState::Idle => None,
            RouteState::Animating(anim) => {
                if reduce_motion {
                    self.state = RouteState::Idle;
                    return None;
                }
                let start = *anim.start.get_or_insert(now);
                let elapsed = now.saturating_duration_since(start).as_secs_f32();
                let t = (elapsed / anim.duration).clamp(0., 1.);
                if t >= 1. {
                    self.state = RouteState::Idle;
                    return None;
                }
                window.request_animation_frame();
                let eased = 1. - (1. - t).powi(3);
                let progress = anim.start_progress + (1. - anim.start_progress) * eased;
                let frame = match anim.kind {
                    RouteKind::Push => RouteFrame {
                        under: anim.from.clone(),
                        over: current.clone(),
                        kind: RouteKind::Push,
                        progress,
                        active_is_over: true,
                        interactive_over: true,
                    },
                    RouteKind::Pop => RouteFrame {
                        under: current.clone(),
                        over: anim.from.clone(),
                        kind: RouteKind::Pop,
                        progress,
                        active_is_over: false,
                        interactive_over: false,
                    },
                    RouteKind::CrossFade => RouteFrame {
                        under: anim.from.clone(),
                        over: current.clone(),
                        kind: RouteKind::CrossFade,
                        progress,
                        active_is_over: true,
                        interactive_over: true,
                    },
                };
                Some(frame)
            }
            RouteState::BackGesture(gesture) => {
                if reduce_motion {
                    return None;
                }
                Some(RouteFrame {
                    under: gesture.target.clone(),
                    over: current.clone(),
                    kind: RouteKind::Pop,
                    progress: gesture.progress,
                    active_is_over: true,
                    interactive_over: false,
                })
            }
            RouteState::BackCancelling(cancel) => {
                if reduce_motion {
                    self.state = RouteState::Idle;
                    return None;
                }
                let elapsed = now.saturating_duration_since(cancel.start).as_secs_f32();
                let t = (elapsed / cancel.duration).clamp(0., 1.);
                let progress = cancel.from * (1. - t).powi(3);
                if t >= 1. || progress <= 1e-4 {
                    self.state = RouteState::Idle;
                    return None;
                }
                window.request_animation_frame();
                Some(RouteFrame {
                    under: cancel.target.clone(),
                    over: current.clone(),
                    kind: RouteKind::Pop,
                    progress,
                    active_is_over: true,
                    interactive_over: false,
                })
            }
        }
    }
}

pub(super) fn edge_divider(ui: Ui, opacity: f32) -> Div {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .left_0()
        .w(px(1.))
        .bg(rgb(ui.colors.border).opacity(opacity))
}

/// A single finger can move from Logs through Nodes and into the left drawer.
pub(super) struct NetworkDrag {
    drag: HorizontalDrag,
    page_width: f32,
    drawer_width: f32,
}

impl NetworkDrag {
    fn new(x: f32, tab: f32, drawer: f32, page_width: f32, drawer_width: f32, now: Instant) -> Self {
        let last = NetworkTab::Logs.position();
        let width = last * page_width + drawer_width;
        let position = (last - tab) * page_width + drawer * drawer_width;
        Self {
            drag: HorizontalDrag::new(x, position / width, width, now),
            page_width,
            drawer_width,
        }
    }

    /// Zero is the boundary between a fully visible Nodes tab and the drawer.
    fn offset(&self) -> f32 {
        self.drag.fraction * self.drag.width - NetworkTab::Logs.position() * self.page_width
    }

    pub(super) fn tab_fraction(&self) -> f32 {
        (-self.offset() / self.page_width).clamp(0., NetworkTab::Logs.position())
    }

    pub(super) fn drawer_fraction(&self) -> f32 {
        if self.drawer_width > 0. {
            (self.offset() / self.drawer_width).clamp(0., 1.)
        } else {
            0.
        }
    }

    fn finish(mut self, x: f32, cancelled: bool, tabs: &mut NetworkPage, drawer: &mut Drawer, now: Instant) {
        let velocity = self.drag.release_velocity(x, now);
        self.drag.update(x, now);
        let tab = self.tab_fraction();
        let reveal = self.drawer_fraction();
        // Apply the fling only to the surface the finger actually moved into.
        let target = if cancelled {
            tabs.tab
        } else {
            let lower = tab.floor();
            let fraction = tab - lower;
            let advance = if velocity.abs() >= FLING_VELOCITY_PX_PER_SEC {
                velocity < 0. && fraction > 0.
            } else if tab >= tabs.tab.position() {
                fraction >= OPEN_COMMIT_FRACTION
            } else {
                fraction > CLOSE_COMMIT_FRACTION
            };
            NetworkTab::ALL[lower as usize + usize::from(advance)]
        };
        let distance = target.position() - tab;
        let duration = settle_duration(DRAWER_TRANSITION_SECS, distance.abs(), self.page_width,
            -velocity * distance.signum());
        tabs.settle(target, tab, Duration::from_secs_f32(duration));
        let drawer_velocity = if reveal > 0. { velocity } else { 0. };
        drawer.settle_drag(reveal, self.drawer_width, drawer_velocity, cancelled, now);
    }
}

fn starts_in_page(start: f32, width: f32, back_insets: Option<[f32; 2]>) -> bool {
    back_insets.is_some_and(|[left, right]| (left..width - right).contains(&start))
}

impl Mobile {
    pub(super) fn navigation_drawer(
        &self,
        position: f32,
        width: f32,
        edges: [f32; 4],
        ui: Ui,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let [left, top, _, bottom] = edges;
        let close = || {
            cx.listener(|this, _: &ClickEvent, _, cx| {
                this.drawer.set_open(false);
                this.sync_back(cx);
                cx.notify();
            })
        };
        let destination = |id, label: &'static str, icon, page: Page| {
            let selected = self.page == page;
            ui.button(
                Ghost,
                id,
                div().h(px(48.)).flex().items_center().child(label),
            )
            .row()
            .icon(icon)
            .pressed(selected)
            .role(Role::Button)
            .aria_label(label)
            .aria_selected(selected)
            .on_click(cx.listener(move |this, _, _, cx| {
                if matches!(page, Page::Sessions(_)) {
                    this.show_sessions(None, cx);
                } else {
                    this.navigate(page.clone(), cx);
                }
                cx.notify();
            }))
        };
        let status = match &self.gateway_status {
            GatewayStatus::Running { .. } => "Gateway running",
            GatewayStatus::Starting => "Starting gateway…",
            GatewayStatus::Restarting => "Restarting gateway…",
            GatewayStatus::Stopping => "Stopping gateway…",
            GatewayStatus::Stopped => "Gateway stopped",
            GatewayStatus::Failed(_) => "Gateway offline",
        };
        let footer = devices::local_device_footer(ui, DEVICE_NAME.borrow().effective().into(), Some(status))
            .children(self.app_updates.sidebar_action(ui, cx));
        // Subtle parallax glide behind the sliding main screen.
        let parallax_x = -width * 0.25 * (1. - position);
        div()
            .id("navigation-drawer")
            .role(Role::Navigation)
            .aria_label("Navigation")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(parallax_x))
            .w(px(width))
            .overflow_y_scroll()
            .track_scroll(&self.drawer_scroll)
            .smooth_scroll_wheel()
            .restrict_scroll_to_axis()
            .bg(rgb(ui.colors.card))
            .flex()
            .flex_col()
            .pl(px(left + 12.))
            .pr_3()
            .pt(px(top + 12.))
            .pb(px(bottom + 12.))
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pl_1()
                    .child(ui.app_logo(32.))
                    .child(single_line(heading("Paxri").flex_1()))
                    .child(
                        ui.icon_button(
                            Ghost,
                            "close-navigation",
                            Icon::Close,
                            "Close navigation menu",
                        )
                        .role(Role::Button)
                        .aria_label("Close navigation menu")
                        .on_click(close()),
                    ),
            )
            .child(ui.separator())
            .child(destination(
                "nav-devices",
                "Devices",
                Icon::Monitor,
                Page::Devices,
            ))
            .child(destination(
                "nav-sessions",
                "Sessions",
                Icon::Terminal,
                Page::Sessions(None),
            ))
            .child(destination(
                "nav-forwards",
                "Port forwarding",
                Icon::Forward,
                Page::Forwards(None),
            ))
            .child(destination("nav-network", "Network status", Icon::Globe, Page::Network))
            .child(destination(
                "nav-settings",
                "Settings",
                Icon::Settings,
                Page::Settings,
            ))
            .child(div().flex_1())
            .child(ui.separator())
            .child(div().px_3().py_2().child(footer))
    }

    pub(super) fn navigation_scrim(
        &self,
        position: f32,
        ui: Ui,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id("navigation-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(ui.colors.modal_overlay).opacity(position * 0.65))
            .child(edge_divider(ui, position))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.drawer.set_open(false);
                this.sync_back(cx);
                cx.notify();
            }))
    }

    pub(super) fn drawer_gesture_layer(
        &self,
        drawer_width: f32,
        viewport_width: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let view = cx.entity();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                window.on_mouse_event(move |event: &TouchDragEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    let x = f32::from(event.position.x);
                    match event.phase {
                        TouchPhase::Started => {
                            let dx = f32::from(event.position.x - event.start_position.x);
                            let dy = f32::from(event.position.y - event.start_position.y);
                            // Skip touch-down offers so taps and vertical scrolls proceed untouched.
                            let start = f32::from(event.start_position.x);
                            if dx == 0. || !starts_in_page(start, viewport_width, *BACK_INSETS.lock().unwrap()) {
                                return;
                            }
                            let claimed = view.update(cx, |this, cx| {
                                if this.modal.is_some() || DropdownState::has_open(cx) {
                                    return false;
                                }
                                if this.drawer.is_active() && (this.page != Page::Network || this.drawer.open) {
                                    if drawer_width <= 1. || dx.abs() <= dy.abs() {
                                        return false;
                                    }
                                    this.drawer.begin_drag(x, drawer_width, cx.reduce_motion());
                                    cx.notify();
                                    return true;
                                }
                                if this.page == Page::Network {
                                    if viewport_width <= 1. || dx.abs() <= dy.abs() * 1.25
                                        || this.route.is_active()
                                    {
                                        return false;
                                    }
                                    let now = Instant::now();
                                    let reduce_motion = cx.reduce_motion();
                                    let tab = this.network_page.position(reduce_motion);
                                    this.network_page.finish_motion();
                                    let drawer = this.drawer.take_drag_position(reduce_motion, now);
                                    let mut swipe = NetworkDrag::new(start, tab, drawer, viewport_width, drawer_width, now);
                                    swipe.drag.update(x, now);
                                    this.network_drag = Some(swipe);
                                    cx.notify();
                                    return true;
                                }
                                if dx <= 0. || dx < dy.abs() * 1.25 {
                                    return false;
                                }
                                if this.can_open_drawer(cx) && drawer_width > 1. {
                                    this.drawer.begin_drag(x, drawer_width, cx.reduce_motion());
                                    cx.notify();
                                    return true;
                                }
                                if this.can_swipe_back(cx)
                                    && viewport_width > 1.
                                    && let Some(target) = this.back_target()
                                {
                                    this.route.begin_back_drag(target, x, viewport_width);
                                    cx.notify();
                                    return true;
                                }
                                false
                            });
                            if claimed {
                                window.prevent_default();
                                cx.stop_propagation();
                            }
                        }
                        TouchPhase::Moved => {
                            let handled = view.update(cx, |this, cx| {
                                if let Some(swipe) = &mut this.network_drag {
                                    if swipe.drag.update(x, Instant::now()) { cx.notify(); }
                                    return true;
                                }
                                if this.drawer.is_dragging() {
                                    if this.drawer.update_drag(x) {
                                        cx.notify();
                                    }
                                    return true;
                                }
                                if this.route.is_dragging() {
                                    if this.route.update_back_drag(x) {
                                        cx.notify();
                                    }
                                    return true;
                                }
                                false
                            });
                            if handled {
                                cx.stop_propagation();
                            }
                        }
                        TouchPhase::Ended | TouchPhase::Cancelled => {
                            let cancelled = event.phase == TouchPhase::Cancelled;
                            let handled = view.update(cx, |this, cx| {
                                let was_open = this.drawer.open;
                                let handled = if let Some(swipe) = this.network_drag.take() {
                                    swipe.finish(x, cancelled, &mut this.network_page, &mut this.drawer, Instant::now());
                                    if this.editing_hidden_network_search() {
                                        this.dismiss_keyboard(Some(window), cx);
                                    }
                                    true
                                } else {
                                    this.drawer.end_drag(x, cancelled)
                                };
                                if handled {
                                    if !was_open && this.drawer.open {
                                        this.dismiss_keyboard(Some(window), cx);
                                    }
                                    this.sync_back(cx);
                                    cx.notify();
                                    return true;
                                }
                                if let Some(result) = this.route.end_back_drag(x, cancelled) {
                                    if let Ok((target, velocity, width)) = result {
                                        this.commit_swipe_back(target, velocity, width, cx);
                                    }
                                    cx.notify();
                                    return true;
                                }
                                false
                            });
                            if handled {
                                cx.stop_propagation();
                            }
                        }
                    }
                });
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{BACK_PREVIEW_TRAVEL, Drawer, RouteKind, RouteState, Router};
    use crate::Page;
    use std::time::{Duration, Instant};

    #[test]
    fn network_status_transition_follows_its_entry_point_and_back_action() {
        let peer = Page::Peer("paired-device".into());
        let mut route = Router::default();
        for (from, to, back, expected) in [
            (peer.clone(), Page::Network, false, RouteKind::Push),
            (Page::Network, peer, true, RouteKind::Pop),
            (Page::Devices, Page::Network, false, RouteKind::CrossFade),
            (Page::Network, Page::Devices, true, RouteKind::Pop),
        ] {
            route.transition(from, &to, back);
            assert!(matches!(&route.state, RouteState::Animating(a) if a.kind == expected));
        }
    }

    #[test]
    fn a_new_drag_takes_over_a_settling_animation_without_a_render_frame() {
        let start = Instant::now();
        let now = start + Duration::from_millis(40);
        for reduced in [false, true] {
            let mut tabs = Drawer::default();
            tabs.settle_drag(0.6, 400., 0., false, start);
            let position = tabs.take_drag_position(reduced, now);
            if reduced {
                assert_eq!(position, 1.);
            } else {
                assert!(position > 0.6 && position < 1.);
            }
            assert!(tabs.transition.is_none());
            let swipe = super::NetworkDrag::new(50., position, 0., 400., 300., now);
            assert!((swipe.tab_fraction() - position).abs() < 1e-5);
        }
    }

    #[test]
    fn remaining_finger_travel_reveals_the_drawer_and_reverses_through_nodes() {
        let now = Instant::now();
        let mut swipe = super::NetworkDrag::new(30., 0.25, 0., 400., 300., now);
        swipe.drag.update(110., now);
        assert!((swipe.tab_fraction() - 0.05).abs() < 1e-5);
        assert_eq!(swipe.drawer_fraction(), 0.);
        swipe.drag.update(190., now);
        assert_eq!(swipe.tab_fraction(), 0.);
        assert!((swipe.drawer_fraction() - 0.2).abs() < 1e-5);
        swipe.drag.update(90., now);
        assert_eq!(swipe.drawer_fraction(), 0.);
        assert!((swipe.tab_fraction() - 0.1).abs() < 1e-5);
    }

    #[test]
    fn nodes_opens_the_drawer_and_logs_stops_at_the_far_end() {
        let now = Instant::now();
        use super::{NetworkPage, NetworkTab::*};
        for (initial, distance, cancelled, target, expected_drawer) in [
            (Nodes, 150., false, Nodes, true),
            (Nodes, 150., true, Nodes, false),
            (Nodes, 20., false, Nodes, false),
            (Nodes, -180., false, Logs, false),
            (Logs, 180., false, Nodes, false),
            (Logs, -150., false, Logs, false),
        ] {
            let mut tabs = NetworkPage::default();
            tabs.tab = initial;
            let mut drawer = Drawer::default();
            let mut swipe = super::NetworkDrag::new(50., initial.position(), 0., 400., 300., now);
            let x = 50. + distance;
            swipe.drag.update(x, now + Duration::from_millis(200));
            swipe.finish(x, cancelled, &mut tabs, &mut drawer, now + Duration::from_millis(300));
            assert_eq!(tabs.tab, target);
            assert_eq!(drawer.open, expected_drawer);
        }
    }

    #[test]
    fn page_gestures_start_outside_the_system_back_insets() {
        let inside = |x| super::starts_in_page(x, 360., Some([24., 30.]));
        assert!(!inside(0.) && !inside(23.9));
        assert!(inside(24.) && inside(329.9));
        assert!(!inside(330.) && !inside(359.));
        assert!(super::starts_in_page(0., 360., Some([0., 0.])));
        assert!(!super::starts_in_page(100., 360., None));
    }

    #[test]
    fn back_interrupts_tab_motion_at_the_selected_tab() {
        let now = Instant::now();
        let mut pager = Drawer::default();
        pager.set_open_at(true, now);
        assert!(pager.is_active());
        pager.finish_motion();
        assert_eq!(pager.fraction_at(now), 1.);
        pager.begin_drag_at(0., 400., false, now);
        pager.update_drag_at(-160., now + Duration::from_millis(20));
        pager.finish_motion();
        assert_eq!(pager.fraction_at(now), 1.);
        assert!(!pager.is_dragging());
    }

    #[test]
    fn drag_follows_finger_and_reanchors_at_edges() {
        let mut drawer = Drawer::default();
        let t0 = Instant::now();
        drawer.begin_drag_at(20., 300., false, t0);
        assert_eq!(drawer.fraction_at(t0), 0.);

        assert!(drawer.update_drag_at(170., t0 + Duration::from_millis(16)));
        assert!((drawer.fraction_at(t0 + Duration::from_millis(16)) - 0.5).abs() < 1e-4);

        // Overshoot past 1.0, then reverse: should respond on the very next pixel without dead zone.
        assert!(drawer.update_drag_at(400., t0 + Duration::from_millis(32)));
        assert_eq!(drawer.fraction_at(t0 + Duration::from_millis(32)), 1.);
        assert!(drawer.update_drag_at(370., t0 + Duration::from_millis(48)));
        assert!((drawer.fraction_at(t0 + Duration::from_millis(48)) - 0.9).abs() < 1e-4);
    }

    #[test]
    fn slow_release_uses_hysteresis_and_fast_flick_commits() {
        let mut drawer = Drawer::default();
        let t0 = Instant::now();

        // Slow drag to 40% from closed -> commits open.
        drawer.begin_drag_at(0., 300., false, t0);
        drawer.update_drag_at(120., t0 + Duration::from_millis(200));
        drawer.end_drag_at(120., false, t0 + Duration::from_millis(300));
        assert!(drawer.open);

        // Fast short flick left from open -> commits closed despite staying above 65%.
        let t1 = t0 + Duration::from_secs(1);
        drawer.begin_drag_at(250., 300., false, t1);
        drawer.update_drag_at(210., t1 + Duration::from_millis(20));
        drawer.end_drag_at(200., false, t1 + Duration::from_millis(30));
        assert!(!drawer.open);
    }

    #[test]
    fn cancelled_drag_restores_previous_state() {
        let mut drawer = Drawer::default();
        let t0 = Instant::now();
        drawer.begin_drag_at(0., 300., false, t0);
        drawer.update_drag_at(240., t0 + Duration::from_millis(20));
        drawer.end_drag_at(240., true, t0 + Duration::from_millis(30));
        assert!(!drawer.open);
    }

    #[test]
    fn damped_back_drag_commits_using_finger_travel() {
        let mut route = Router::default();
        let start = Instant::now();
        let release = start + Duration::from_millis(400);
        route.begin_back_drag_at(Page::Settings, 0., 400., start);
        route.update_back_drag_at(160., start + Duration::from_millis(200));
        let Some(Ok((target, velocity, width))) = route.end_back_drag_at(160., false, release) else {
            panic!("a slow swipe across 40% of the screen should commit");
        };
        route.transition_at(Page::Devices, &target, true, velocity, width, release);
        let RouteState::Animating(animation) = route.state else {
            panic!("expected the rest of the return animation");
        };
        assert!((animation.start_progress - 0.4 * BACK_PREVIEW_TRAVEL).abs() < 1e-4);
    }

    #[test]
    fn grabbing_a_cancelling_back_preview_preserves_its_position() {
        let mut route = Router::default();
        let now = Instant::now();
        route.begin_predictive_back(Page::Settings);
        route.update_predictive_back(0.8);
        route.cancel_back_at(now);
        route.begin_back_drag_at(Page::Settings, 50., 400., now);
        route.update_back_drag_at(90., now + Duration::from_millis(20));
        let RouteState::BackGesture(gesture) = route.state else {
            panic!("expected a new drag");
        };
        assert!((gesture.progress - 0.9 * BACK_PREVIEW_TRAVEL).abs() < 1e-4);
    }
}
