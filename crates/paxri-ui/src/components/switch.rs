//! Settings switch shared by touch, mouse and keyboard input.
use super::*;
use std::{rc::Rc, time::{Duration, Instant}};

const THUMB: Pixels = px(14.);
const INSET: Pixels = px(2.);
const TRAVEL: Pixels = px(12.);
const DRAG_SLOP: Pixels = px(2.);
const SWITCH_DURATION: Duration = Duration::from_millis(100);

type Change = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

struct Drag {
    origin: Pixels,
    from: f32,
    position: f32,
}

impl Drag {
    fn move_to(&mut self, x: Pixels) {
        self.position = (self.from + (x - self.origin) / TRAVEL).clamp(0., 1.);
    }
}

struct SwitchState {
    on: bool,
    from: f32,
    since: Instant,
    press: Option<Point<Pixels>>,
    drag: Option<Drag>,
    suppress_click: bool,
}

impl SwitchState {
    fn new(on: bool, now: Instant) -> Self {
        Self {
            on,
            from: u8::from(on) as f32,
            since: now,
            press: None,
            drag: None,
            suppress_click: false,
        }
    }

    fn position(&self, now: Instant, reduced: bool) -> f32 {
        if let Some(drag) = &self.drag {
            return drag.position;
        }
        let target = u8::from(self.on) as f32;
        let t = now.duration_since(self.since).div_duration_f32(SWITCH_DURATION);
        if reduced || t >= 1. {
            return target;
        }
        self.from + (target - self.from) * (t * t * (3. - 2. * t))
    }

    fn move_thumb(&mut self, origin: Pixels, x: Pixels, now: Instant, reduced: bool) {
        let from = self.position(now, reduced);
        let drag = self.drag.get_or_insert(Drag {
            origin,
            from,
            position: from,
        });
        drag.move_to(x);
    }

    fn release(&mut self, x: Pixels, now: Instant) -> Option<bool> {
        let drag = self.drag.as_mut()?;
        drag.move_to(x);
        let next = drag.position >= 0.5;
        self.cancel(now);
        (next != self.on).then_some(next)
    }

    fn cancel(&mut self, now: Instant) {
        self.press = None;
        if let Some(drag) = self.drag.take() {
            self.from = drag.position;
            self.since = now;
        }
    }
}

#[derive(IntoElement)]
pub struct Switch {
    ui: Ui,
    id: &'static str,
    on: bool,
    disabled: bool,
    change: Change,
}

impl Ui {
    pub fn switch(
        self,
        id: &'static str,
        on: bool,
        change: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Switch {
        Switch {
            ui: self,
            id,
            on,
            change: Rc::new(change),
            disabled: false,
        }
    }
}

impl Switch {
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for Switch {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            ui,
            id,
            on,
            disabled,
            change,
        } = self;
        let now = Instant::now();
        let state = window.use_keyed_state((ElementId::from(id), "switch"), cx, |w, cx| {
            cx.observe_window_activation(w, |s: &mut SwitchState, w, cx| {
                if !w.is_window_active() {
                    s.cancel(Instant::now());
                    cx.notify();
                }
            })
            .detach();
            SwitchState::new(on, now)
        });
        let position = state.update(cx, |s, cx| {
            if disabled || on != s.on {
                s.cancel(now);
            }
            if on != s.on {
                s.from = s.position(now, cx.reduce_motion());
                s.since = now;
                s.on = on;
            }
            let p = s.position(now, cx.reduce_motion());
            if s.drag.is_none() && p != u8::from(on) as f32 {
                window.request_animation_frame();
            }
            p
        });
        let colors = ui.colors;
        let mix = |off, on| rgb(off).blend(rgb(on).opacity(position));
        let track = div()
            .relative()
            .w(THUMB + TRAVEL + INSET * 2.)
            .h(THUMB + INSET * 2.)
            .rounded_full()
            .bg(mix(colors.border, colors.primary.background))
            .child(
                div()
                    .absolute()
                    .top(INSET)
                    .left(INSET + TRAVEL * position)
                    .size(THUMB)
                    .rounded_full()
                    .bg(mix(colors.card, colors.primary.foreground)),
            );
        let label = div()
            .flex()
            .items_center()
            .gap(SPACE_2)
            .child(
                div()
                    .min_w(rems(1.5))
                    .text_right()
                    .child(if on { "On" } else { "Off" }),
            )
            .child(track);
        let mut button = ui
            .button(ButtonVariant::Ghost, id, label)
            .role(Role::Switch)
            .aria_toggled(on.into())
            .disabled(disabled);
        if !disabled {
            let click_state = state.clone();
            let toggle = change.clone();
            let down = state.clone();
            button = button
                .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                    down.update(cx, |s, _| {
                        s.press = Some(event.position);
                        s.suppress_click = false;
                    });
                })
                .on_click(move |event, w, cx| {
                    if event.standard_click()
                        && !(matches!(event, ClickEvent::Mouse(_))
                            && click_state.read(cx).suppress_click)
                    {
                        toggle(&!on, w, cx);
                    }
                });
        }
        div()
            .relative()
            .flex_none()
            .child(button)
            .when(!disabled, |root| root.child(drag_events(state, change)))
    }
}

fn drag_events(state: Entity<SwitchState>, change: Change) -> impl IntoElement {
    canvas(
        |bounds, w, _| w.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |_, hit, w, _| {
            let mouse = state.clone();
            w.on_mouse_event(move |e: &MouseMoveEvent, phase, w, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                let Some(start) = mouse.read(cx).press else { return };
                mouse.update(cx, |s, cx| {
                    let dx = (e.position.x - start.x).abs();
                    let dy = (e.position.y - start.y).abs();
                    if e.pressed_button != Some(MouseButton::Left) || !w.is_window_active() {
                        s.cancel(Instant::now());
                    } else if s.drag.is_some() || (dx >= DRAG_SLOP && dx > dy) {
                        s.suppress_click = true;
                        s.move_thumb(start.x, e.position.x, Instant::now(), cx.reduce_motion());
                    } else if dy >= DRAG_SLOP && dy > dx {
                        s.suppress_click = true;
                        s.press = None;
                    }
                    cx.notify();
                });
            });
            let up = state.clone();
            let mouse_change = change.clone();
            w.on_mouse_event(move |e: &MouseUpEvent, phase, w, cx| {
                if phase != DispatchPhase::Capture
                    || e.button != MouseButton::Left
                    || up.read(cx).press.is_none()
                {
                    return;
                }
                let next = up.update(cx, |s, cx| {
                    s.press = None;
                    let next = s.release(e.position.x, Instant::now());
                    cx.notify();
                    next
                });
                if let Some(next) = next {
                    mouse_change(&next, w, cx);
                }
            });

            w.on_mouse_event(move |e: &TouchDragEvent, phase, w, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if e.phase == TouchPhase::Started {
                    // Claim horizontal movement only. Ordinary taps and vertical page pans use GPUI's recognizer.
                    if !hit.is_hovered(w) {
                        return;
                    }
                    if e.start_position == e.position {
                        w.limit_horizontal_drag_slop(DRAG_SLOP);
                        return;
                    }
                } else if state.read(cx).drag.is_none() {
                    return;
                }
                let next = state.update(cx, |s, cx| {
                    let now = Instant::now();
                    let next = match e.phase {
                        TouchPhase::Started | TouchPhase::Moved => {
                            s.move_thumb(e.start_position.x, e.position.x, now, cx.reduce_motion());
                            None
                        }
                        TouchPhase::Ended => s.release(e.position.x, now),
                        TouchPhase::Cancelled => {
                            s.cancel(now);
                            None
                        }
                    };
                    cx.notify();
                    next
                });
                w.prevent_default();
                cx.stop_propagation();
                if let Some(next) = next {
                    change(&next, w, cx);
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

#[cfg(test)]
mod tests {
    use super::{SWITCH_DURATION, SwitchState};
    use gpui::px;
    use std::time::{Duration, Instant};

    #[test]
    fn drag_follows_position_and_commits_only_on_crossing() {
        let now = Instant::now();
        let mut s = SwitchState::new(false, now);
        s.move_thumb(px(90.), px(93.), now, false);
        assert_eq!(s.position(now, false), 0.25);
        s.move_thumb(px(90.), px(110.), now, false);
        assert_eq!(s.position(now, false), 1.);
        s.move_thumb(px(90.), px(95.), now, false);
        assert_eq!(s.release(px(95.), now), None);
        assert_eq!(s.position(now + SWITCH_DURATION, false), 0.);
        s.move_thumb(px(50.), px(57.), now + Duration::from_secs(1), false);
        assert_eq!(s.release(px(57.), now + Duration::from_secs(1)), Some(true));
    }

    #[test]
    fn cancelled_drag_settles_and_can_be_grabbed_mid_animation() {
        let now = Instant::now();
        let mut s = SwitchState::new(true, now);
        s.move_thumb(px(10.), px(1.), now, true);
        assert_eq!(s.position(now, true), 0.25);
        s.cancel(now);
        assert_eq!(s.position(now, true), 1.);
        let halfway = now + SWITCH_DURATION / 2;
        let p = s.position(halfway, false);
        assert!((p - 0.625).abs() < 0.001);
        s.move_thumb(px(40.), px(37.), halfway, false);
        assert!((s.position(halfway, false) - (p - 0.25)).abs() < 0.001);
    }
}
