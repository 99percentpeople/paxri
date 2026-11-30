//! Reversible visibility transition for transient overlays.
use gpui::*;
use std::time::Instant;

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
        let elapsed = self
            .changed
            .map_or(0., |at| now.duration_since(at).as_secs_f32() / 0.15);
        if self.open {
            (self.start + elapsed).min(1.)
        } else {
            (self.start - elapsed).max(0.)
        }
    }

    pub fn set_open(&mut self, open: bool, cx: &App) {
        if self.open == open {
            return;
        }
        let now = Instant::now();
        self.start = if cx.reduce_motion() {
            u8::from(open) as f32
        } else {
            self.phase(now)
        };
        self.changed = Some(now);
        self.open = open;
    }

    /// Keep closing content mounted until its last visible frame.
    pub fn progress(&self, window: &Window, cx: &App) -> Option<f32> {
        let target = u8::from(self.open) as f32;
        let phase = if cx.reduce_motion() {
            target
        } else {
            self.phase(Instant::now())
        };
        if phase != target {
            window.request_animation_frame();
        }
        (self.open || phase > 0.).then_some(phase * phase * (3. - 2. * phase))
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
