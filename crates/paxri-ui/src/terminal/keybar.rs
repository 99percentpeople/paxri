//! Mobile terminal controls. The host orders actions with IME commits and provides haptics.
use super::keys;
use crate::theme::{self, CONTROL_RADIUS, TextRole, TypographyExt};
use gpui::{prelude::*, *};
use paxri_config::keybar::{KeyHaptics, KeybarSettings, label};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone)]
pub enum Action {
    Haptic(KeyHaptics),
    Keyboard,
    Key(String),
    Hold(usize),
    Release { index: usize, tap: bool },
    Cancel(usize),
}

fn modifier(key: &str) -> Option<usize> {
    ["Ctrl", "Alt", "Shift"]
        .iter()
        .position(|&name| key == name)
}

#[derive(Default)]
struct Modifier {
    held: usize,
    latched: bool,
    used: bool,
}

#[derive(Default)]
pub struct Chord([Modifier; 3]);

impl Chord {
    fn modifiers(&self, first: bool) -> Modifiers {
        let [control, alt, shift] = self
            .0
            .each_ref()
            .map(|m| m.held > 0 || (first && m.latched));
        Modifiers {
            control,
            alt,
            shift,
            ..Default::default()
        }
    }

    /// Call after committing any outstanding composition, including on modifier release.
    pub fn apply(&mut self, action: &Action, application_cursor: bool) -> Option<Vec<u8>> {
        match action {
            Action::Hold(i) => {
                let m = &mut self.0[*i];
                if m.held == 0 {
                    m.used = false;
                }
                m.held += 1;
            }
            Action::Release { index, tap } => {
                let m = &mut self.0[*index];
                if m.held == 0 {
                    return None;
                }
                m.held -= 1;
                if m.held == 0 && !m.used && *tap {
                    m.latched ^= true;
                }
            }
            Action::Cancel(i) => {
                let m = &mut self.0[*i];
                m.held = m.held.saturating_sub(1);
                m.latched = false;
            }
            Action::Key(value) => return self.input(value, true, application_cursor),
            _ => {}
        }
        None
    }

    pub fn input(&mut self, value: &str, named: bool, application_cursor: bool) -> Option<Vec<u8>> {
        let first = self.modifiers(true);
        let held = self.modifiers(false);
        for m in &mut self.0 {
            m.latched = false;
            m.used |= m.held > 0;
        }
        if !named || value.chars().count() == 1 {
            Some(keys::committed_text(value, first, held))
        } else if value == "Space" {
            Some(keys::committed_text(" ", first, held))
        } else {
            let name = if value == "Esc" {
                "escape".into()
            } else {
                value.to_ascii_lowercase()
            };
            keys::named_key(&name, first, application_cursor)
        }
    }
}

struct Press {
    key: String,
    bounds: Bounds<Pixels>,
    start: Point<Pixels>,
    time: Instant,
    sent: bool,
    _repeat: Option<Task<()>>,
}

#[derive(Default)]
pub struct Contacts(HashMap<TouchId, Press>);

impl EventEmitter<Action> for Contacts {}

impl Contacts {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    fn down(
        &mut self,
        event: &TouchEvent,
        bounds: Bounds<Pixels>,
        key: &str,
        haptic: KeyHaptics,
        cx: &mut Context<Self>,
    ) {
        if haptic != KeyHaptics::Off {
            cx.emit(Action::Haptic(haptic));
        }
        let id = event.id;
        let mut sent = false;
        if let Some(i) = modifier(key) {
            cx.emit(Action::Hold(i));
        } else if key != "Keys" && self.0.values().any(|p| modifier(&p.key).is_some()) {
            // The other finger may lift first.
            cx.emit(Action::Key(key.into()));
            sent = true;
        }
        let repeat = matches!(
            key,
            "Backspace"
                | "Delete"
                | "Space"
                | "Left"
                | "Right"
                | "Up"
                | "Down"
                | "PageUp"
                | "PageDown"
        )
        .then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                loop {
                    if this
                        .update(cx, |this, cx| {
                            if let Some(press) = this.0.get_mut(&id) {
                                press.sent = true;
                                cx.emit(Action::Key(press.key.clone()));
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                }
            })
        });
        self.0.insert(
            id,
            Press {
                key: key.into(),
                bounds,
                start: event.position,
                time: Instant::now(),
                sent,
                _repeat: repeat,
            },
        );
        cx.notify();
    }

    fn update_contact(&mut self, event: &TouchEvent, cx: &mut Context<Self>) {
        let Some(p) = self.0.get(&event.id) else {
            return;
        };
        let cancel = event.phase == TouchPhase::Cancelled
            || !p.bounds.contains(&event.position)
            || (event.position - p.start).magnitude() > 8.;
        if !cancel && event.phase != TouchPhase::Ended {
            return;
        }
        let p = self.0.remove(&event.id).unwrap();
        if let Some(index) = modifier(&p.key) {
            cx.emit(if cancel {
                Action::Cancel(index)
            } else {
                Action::Release {
                    index,
                    tap: p.time.elapsed() < Duration::from_millis(500),
                }
            });
        } else if !cancel && !p.sent {
            cx.emit(if p.key == "Keys" {
                Action::Keyboard
            } else {
                Action::Key(p.key)
            });
        }
        cx.notify();
    }
}

/// An interrupted entry keeps its existing clip. Once visible, the whole bar
/// slides down on exit and retraces that path if the back gesture is cancelled.
#[derive(Default)]
pub struct Reveal {
    peak: f32,
}

impl Reveal {
    fn offsets(&mut self, amount: f32) -> (f32, f32) {
        self.peak = self.peak.max(amount);
        (1. - self.peak, self.peak - amount)
    }

    pub fn layer(&mut self, bar: Keybar, amount: f32, height: f32) -> Div {
        let (clip, slide) = self.offsets(amount);
        div()
            .relative()
            .w_full()
            .h(px(height))
            .overflow_hidden()
            .child(
                div()
                    .absolute()
                    .w_full()
                    .top(px((clip + slide) * height))
                    .bottom_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .w_full()
                            .top(px(-clip * height))
                            .h(px(height))
                            .child(bar),
                    ),
            )
    }
}

#[derive(IntoElement)]
pub struct Keybar {
    layout: Arc<KeybarSettings>,
    contacts: Option<Entity<Contacts>>,
    selected: [bool; 3],
}

impl Keybar {
    pub fn preview(layout: Arc<KeybarSettings>) -> Self {
        Self {
            layout,
            contacts: None,
            selected: [false; 3],
        }
    }

    pub fn interactive(mut self, contacts: Entity<Contacts>, chord: &Chord) -> Self {
        self.contacts = Some(contacts);
        self.selected = chord.0.each_ref().map(|m| m.latched || m.held > 0);
        self
    }
}

impl RenderOnce for Keybar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = theme::palette(window, cx);
        let mut style = window.text_style();
        style.font_weight = TextRole::Label.weight();
        let font_size = window.rem_size() * TextRole::Label.size().0;
        // Rows of equal length share column widths, even for custom labels.
        let mut widths = HashMap::new();
        for row in &self.layout.rows {
            let columns = widths
                .entry(row.len())
                .or_insert_with(|| vec![px(38.); row.len()]);
            for (key, width) in row.iter().zip(columns) {
                let text = label(key);
                let run = style.to_run(text.len());
                let line = window.text_system().shape_line(
                    text.to_owned().into(),
                    font_size,
                    &[run],
                    None,
                );
                *width = (*width).max(line.width.ceil() + px(10.));
            }
        }
        let mut panel = div()
            .id("terminal-keys")
            .size_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .occlude()
            .bg(rgb(colors.border))
            .text_role(TextRole::Label);
        let haptic = self.layout.haptics;
        for (i, row) in self.layout.rows.iter().enumerate() {
            let mut strip = div()
                .id(("key-row", i))
                .flex()
                .flex_none()
                .w_full()
                .gap(px(4.))
                .h(px(self.layout.row_height as f32))
                .py(px(2.))
                .overflow_x_scroll();
            for (key, &width) in row.iter().zip(&widths[&row.len()]) {
                let selected = modifier(key).is_some_and(|i| self.selected[i]);
                let pressed = self
                    .contacts
                    .as_ref()
                    .is_some_and(|c| c.read(cx).0.values().any(|p| p.key == *key));
                let mut button = div()
                    .relative()
                    .flex()
                    .flex_none()
                    .flex_grow(1.)
                    .w(width)
                    .h_full()
                    .items_center()
                    .justify_center()
                    .rounded(CONTROL_RADIUS)
                    .bg(rgb(if pressed || selected {
                        colors.input_border
                    } else {
                        colors.secondary.background
                    }))
                    .text_color(rgb(if selected {
                        colors.terminal.ansi[4]
                    } else {
                        colors.secondary.foreground
                    }))
                    .child(label(key).to_owned());
                if let Some(state) = self.contacts.clone() {
                    let key = key.clone();
                    button = button.child(
                        canvas(
                            |bounds, w, _| w.insert_hitbox(bounds, HitboxBehavior::Normal),
                            move |bounds, hit, w, _| {
                                w.on_mouse_event(move |event: &TouchEvent, phase, w, cx| {
                                    if phase.bubble()
                                        && event.phase == TouchPhase::Started
                                        && bounds.contains(&event.position)
                                        && hit.is_hovered_at(event.position, w)
                                    {
                                        state.update(cx, |s, cx| {
                                            s.down(event, bounds, &key, haptic, cx)
                                        });
                                    }
                                });
                            },
                        )
                        .absolute()
                        .inset_0()
                        .size_full(),
                    );
                }
                strip = strip.child(button);
            }
            panel = panel.child(strip);
        }
        panel.child(
            canvas(
                |_, _, _| (),
                move |bounds, _, w, _| {
                    // The row's horizontal pan takes precedence over page navigation.
                    w.on_mouse_event(move |event: &TouchDragEvent, phase, _, cx| {
                        if phase.bubble()
                            && event.phase == TouchPhase::Started
                            && bounds.contains(&event.start_position)
                        {
                            cx.stop_propagation();
                        }
                    });
                    if let Some(state) = self.contacts {
                        w.on_mouse_event(move |event: &TouchEvent, phase, _, cx| {
                            if phase.bubble() && event.phase != TouchPhase::Started {
                                state.update(cx, |s, cx| s.update_contact(event, cx));
                            }
                        });
                    }
                },
            )
            .absolute()
            .inset_0()
            .size_full(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Chord, Reveal, modifier};

    #[test]
    fn tap_latches_once_and_hold_spans_ime_commits() {
        let mut chord = Chord::default();
        let ctrl = modifier("Ctrl").unwrap();
        let tap = Action::Release {
            index: ctrl,
            tap: true,
        };
        chord.apply(&Action::Hold(ctrl), false);
        chord.apply(&tap, false);
        assert_eq!(chord.input("cd", false, false).unwrap(), b"\x03d");
        chord.apply(&Action::Hold(ctrl), false);
        assert_eq!(chord.input("cd", false, false).unwrap(), b"\x03\x04");
        chord.apply(&tap, false);
        assert_eq!(chord.input("c", false, false).unwrap(), b"c");
    }

    #[test]
    fn duplicate_modifier_contacts_release_independently() {
        let mut chord = Chord::default();
        let shift = modifier("Shift").unwrap();
        chord.apply(&Action::Hold(shift), false);
        chord.apply(&Action::Hold(shift), false);
        chord.apply(&Action::Cancel(shift), false);
        assert_eq!(chord.apply(&Action::Key("z".into()), false).unwrap(), b"Z");
        chord.apply(
            &Action::Release {
                index: shift,
                tap: true,
            },
            false,
        );
        assert_eq!(chord.input("z", false, false).unwrap(), b"z");
    }

    #[test]
    fn cancelled_taps_and_long_holds_do_not_latch() {
        let mut chord = Chord::default();
        let alt = modifier("Alt").unwrap();
        for action in [
            Action::Cancel(alt),
            Action::Release {
                index: alt,
                tap: false,
            },
        ] {
            chord.apply(&Action::Hold(alt), false);
            chord.apply(&action, false);
            assert_eq!(chord.input("x", false, false).unwrap(), b"x");
        }
        assert_eq!(chord.input("Left", true, true).unwrap(), b"\x1bOD");
        assert_eq!(chord.input("Space", true, false).unwrap(), b" ");
    }

    #[test]
    fn back_slides_the_whole_panel_and_cancel_retraces_it() {
        let mut reveal = Reveal::default();
        assert_eq!(reveal.offsets(0.5), (0.5, 0.));
        assert_eq!(reveal.offsets(1.), (0., 0.));
        assert_eq!(reveal.offsets(0.5), (0., 0.5));
        assert_eq!(reveal.offsets(0.), (0., 1.));
        assert_eq!(reveal.offsets(0.75), (0., 0.25));
        assert_eq!(reveal.offsets(1.), (0., 0.));
    }

    #[test]
    fn interrupted_entry_only_slides_the_already_visible_part() {
        let mut reveal = Reveal::default();
        assert_eq!(reveal.offsets(0.75), (0.25, 0.));
        assert_eq!(reveal.offsets(0.5), (0.25, 0.25));
        assert_eq!(reveal.offsets(0.875), (0.125, 0.));
    }
}
