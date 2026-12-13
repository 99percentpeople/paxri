//! Reversible visibility transition for overlays and inline details.
use gpui::*;
use std::time::{Duration, Instant};

const ENTER: Duration = Duration::from_millis(180);
const EXIT: Duration = Duration::from_millis(140);

#[derive(Default)]
pub struct OverlayMotion {
    open: bool,
    start: f32,
    changed: Option<Instant>,
}

impl OverlayMotion {
    pub fn scale(progress: f32) -> f32 {
        1. - 0.05 * (1. - progress)
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    fn phase(&self, now: Instant) -> f32 {
        let duration = if self.open { ENTER } else { EXIT };
        let elapsed = self.changed.map_or(0., |at| {
            now.saturating_duration_since(at).div_duration_f32(duration)
        });
        if self.open {
            (self.start + elapsed).min(1.)
        } else {
            (self.start - elapsed).max(0.)
        }
    }

    pub fn set_open(&mut self, open: bool, cx: &App) {
        self.set_open_at(open, Instant::now(), cx.reduce_motion());
    }

    fn set_open_at(&mut self, open: bool, now: Instant, reduced: bool) {
        if self.open == open {
            return;
        }
        self.start = if reduced {
            u8::from(open) as f32
        } else {
            self.phase(now)
        };
        self.changed = Some(now);
        self.open = open;
    }

    fn progress_at(&self, now: Instant, reduced: bool) -> Option<f32> {
        let phase = if reduced {
            u8::from(self.open) as f32
        } else {
            self.phase(now)
        };
        (self.open || phase > 0.).then_some(Self::opacity(phase))
    }

    // A quadratic ease-out on entry becomes an ease-in when traversed backwards.
    pub(super) fn opacity(phase: f32) -> f32 {
        phase * (2. - phase)
    }

    pub(super) fn sample(&self, cx: &App) -> Option<f32> {
        self.progress_at(Instant::now(), cx.reduce_motion())
    }

    pub(super) fn is_animating(&self, progress: f32) -> bool {
        progress != u8::from(self.open) as f32
    }

    /// Keep closing content mounted until its last visible frame.
    pub fn progress(&self, window: &Window, cx: &App) -> Option<f32> {
        let progress = self.sample(cx);
        if progress.is_some_and(|value| self.is_animating(value)) {
            window.request_animation_frame();
        }
        progress
    }
}

#[cfg(test)]
mod tests {
    use super::{ENTER, EXIT, OverlayMotion};
    use std::time::Instant;

    #[test]
    fn entry_settles_and_exit_accelerates_to_completion() {
        let start = Instant::now();
        let mut motion = OverlayMotion::default();
        motion.set_open_at(true, start, false);
        assert_eq!(motion.progress_at(start, false), Some(0.));
        assert_eq!(motion.progress_at(start + ENTER / 2, false), Some(0.75));
        let close = start + ENTER;
        assert_eq!(motion.progress_at(close, false), Some(1.));
        motion.set_open_at(false, close, false);
        assert_eq!(motion.progress_at(close + EXIT / 2, false), Some(0.75));
        assert_eq!(motion.progress_at(close + EXIT, false), None);
    }

    #[test]
    fn both_directions_request_frames_even_at_the_starting_endpoint() {
        let start = Instant::now();
        let mut motion = OverlayMotion::default();
        motion.set_open_at(true, start, false);
        assert!(motion.is_animating(0.));
        assert!(!motion.is_animating(1.));
        motion.set_open_at(false, start + ENTER, false);
        assert!(motion.is_animating(1.));
        assert!(!motion.is_animating(0.));
    }

    #[test]
    fn a_reversal_keeps_the_displayed_frame_and_reduced_motion_finishes_immediately() {
        let start = Instant::now();
        let mut motion = OverlayMotion::default();
        motion.set_open_at(true, start, false);
        let close = start + ENTER / 2;
        motion.set_open_at(false, close, false);
        assert_eq!(motion.progress_at(close, false), Some(0.75));
        let reopen = close + EXIT / 4;
        let visible = motion.progress_at(reopen, false);
        motion.set_open_at(true, reopen, false);
        assert_eq!(motion.progress_at(reopen, false), visible);
        assert_eq!(motion.progress_at(reopen, true), Some(1.));
        motion.set_open_at(false, reopen, true);
        assert_eq!(motion.progress_at(reopen, false), None);
        motion.set_open_at(true, reopen, true);
        assert_eq!(motion.progress_at(reopen, false), Some(1.));
    }
}

/// Paint at the animated size without reflowing text or shifting the scroll position.
pub(super) struct ScaledOverlay {
    pub child: AnyElement,
    pub factors: Size<f32>,
    /// Fraction of the width and height at which the content stays anchored.
    pub anchor: Point<f32>,
}

impl IntoElement for ScaledOverlay {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for ScaledOverlay {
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
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = bounds.origin
            + point(
                bounds.size.width * self.anchor.x,
                bounds.size.height * self.anchor.y,
            );
        window.with_paint_scale(origin, self.factors, |window| self.child.paint(window, cx));
    }
}
