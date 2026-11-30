use super::*;
use alacritty_terminal::grid::{Dimensions, Scroll};
use jni::{EnvUnowned, objects::JClass};
use paxri_ui::terminal::mouse::{TouchMouseDrag, WheelTarget, report, wheel_input};
use std::sync::atomic::Ordering;

pub(super) enum Gesture {
    Keyboard,
    HistoryDrag(TouchDragEvent),
    Tap {
        x: f32,
        y: f32,
    },
    Select {
        x: f32,
        y: f32,
        start: bool,
    },
    AppDrag {
        action: i32,
        x: f32,
        y: f32,
    },
    MoveHandle {
        x: f32,
        y: f32,
        leading: bool,
    },
    FinishSelection {
        copy: bool,
    },
    Paste,
    Scroll {
        dy: f32,
        x: f32,
        y: f32,
        fling: bool,
    },
    Zoom {
        factor: f32,
        finished: bool,
    },
}

// The native terminal view covers the GPUI canvas. Only touches on the painted
// history thumb cross that overlay and go to the shared scrollbar.
static HISTORY_THUMB: std::sync::Mutex<Option<(u64, Bounds<Pixels>)>> = std::sync::Mutex::new(None);

pub(super) fn set_history_thumb(id: u64, bounds: Option<Bounds<Pixels>>) {
    let mut current = HISTORY_THUMB.lock().unwrap();
    if let Some(bounds) = bounds {
        *current = Some((id, bounds));
    } else if current.is_some_and(|(owner, _)| owner == id) {
        *current = None;
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_historyDrag(
    _env: EnvUnowned, _class: JClass, session: i64, action: i32,
    start_x: f32, start_y: f32, x: f32, y: f32,
) -> bool {
    let start_position = point(px(start_x), px(start_y));
    let phase = match action {
        0 if HISTORY_THUMB.lock().unwrap().is_some_and(|(id, bounds)| {
            id == session as u64 && bounds.contains(&start_position)
        }) => TouchPhase::Started,
        1 => TouchPhase::Ended,
        2 => TouchPhase::Moved,
        3 => TouchPhase::Cancelled,
        _ => return false,
    };
    post(Update::Gesture(session as u64, Gesture::HistoryDrag(TouchDragEvent {
        phase, start_position, position: point(px(x), px(y)),
    })));
    true
}

// A drag after long press can use the foreground TUI's own selection.
static DRAG_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_wantsAppDrag(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
) -> bool {
    session != 0 && DRAG_SESSION.load(Ordering::Relaxed) == session as u64
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_appDrag(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    action: i32,
    x: f32,
    y: f32,
) {
    post(Update::Gesture(
        session as u64,
        Gesture::AppDrag { action, x, y },
    ));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_PaxriActivity_startKeyboardSession(
    _env: EnvUnowned,
    _class: JClass,
) {
    gpui_mobile::show_keyboard();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalKeybar_controlRadius(
    _env: EnvUnowned,
    _class: JClass,
) -> f32 {
    theme::CONTROL_RADIUS.into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_tap(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    x: f32,
    y: f32,
) {
    post(Update::Gesture(session as u64, Gesture::Tap { x, y }));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_select(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    x: f32,
    y: f32,
    start: bool,
) {
    post(Update::Gesture(
        session as u64,
        Gesture::Select { x, y, start },
    ));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_moveHandle(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    x: f32,
    y: f32,
    leading: bool,
) {
    post(Update::Gesture(
        session as u64,
        Gesture::MoveHandle { x, y, leading },
    ));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_finishSelection(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    copy: bool,
) {
    post(Update::Gesture(
        session as u64,
        Gesture::FinishSelection { copy },
    ));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_paste(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
) {
    post(Update::Gesture(session as u64, Gesture::Paste));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_keyboard(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
) {
    post(Update::Gesture(session as u64, Gesture::Keyboard));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_scroll(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    dy: f32,
    x: f32,
    y: f32,
    fling: bool,
) {
    post(Update::Gesture(
        session as u64,
        Gesture::Scroll { dy, x, y, fling },
    ));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_paxri_android_TerminalGestures_zoom(
    _env: EnvUnowned,
    _class: JClass,
    session: i64,
    factor: f32,
    finished: bool,
) {
    post(Update::Gesture(
        session as u64,
        Gesture::Zoom { factor, finished },
    ));
}

impl Session {
    pub(super) fn handle_positions(&self, scale: f32) -> [i32; 5] {
        let Some([start, end]) = self.screen.selection_handles() else {
            return [0; 5];
        };
        [start.x, start.y, end.x, end.y, self.screen.font.cell.height]
            .map(|v| (v * scale).round() as i32)
    }
}

#[derive(PartialEq)]
pub(super) struct TouchArea {
    pub(super) session: u64,
    pub(super) rect: [i32; 5],
    pub(super) keys: Arc<KeybarSettings>,
    pub(super) touchable: bool,
    pub(super) animating: bool,
}

impl Mobile {
    pub(super) fn show_terminal_keyboard(&self, id: u64) {
        if let Err(error) = activity_action(&self.android, ActivityAction::ShowTerminalKeyboard(id)) {
            log::warn!("Showing terminal keyboard: {error}");
        }
    }

    pub(super) fn set_touch_area(&mut self, id: u64, rect: [i32; 5], keys: Arc<KeybarSettings>, touchable: bool) {
        let connected = self.session_connected(id);
        let drag = self.sessions.get(&id).is_some_and(|s| {
            s.screen.mouse_enabled(connected)
                && TouchMouseDrag::requested(*s.screen.term.mode())
        });
        DRAG_SESSION.store(if touchable && drag { id } else { 0 }, Ordering::Relaxed);
        let area = TouchArea {
            session: id,
            rect,
            keys,
            touchable,
            animating: id != 0 && (self.route.is_active() || self.keybar_reveal(id) < 1.),
        };
        if self.touch_area.as_ref() == Some(&area) {
            return;
        }
        match activity_action(&self.android, ActivityAction::TouchArea(&area)) {
            Ok(()) => self.touch_area = Some(area),
            Err(error) => log::warn!("Setting terminal touch area: {error}"),
        }
    }

    pub(super) fn handle_gesture(&mut self, id: u64, gesture: Gesture, cx: &mut Context<Self>) {
        if self.page != Page::Terminal(id) {
            return;
        }
        let connected = self.session_connected(id);
        let Some(s) = self.sessions.get_mut(&id) else {
            return;
        };
        match gesture {
            Gesture::HistoryDrag(event) => {
                let window = self.window;
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, w, cx| w.dispatch_event(PlatformInput::TouchDrag(event), cx));
                });
            }
            Gesture::Tap { x, y } if theme::terminal_controls(cx).clickable_links => {
                let (row, col) = s.screen.grid_position(x, y);
                if let Some(link) = s.screen.link_at(row, col) {
                    self.open_link_modal(link.uri, cx);
                    return;
                }
                if connected {
                    if s.screen.mouse_enabled(true) {
                        let mode = *s.screen.term.mode();
                        let cell = s.screen.mouse_cell(x, y);
                        let mut click = report(mode, cell, 0, false, Modifiers::default());
                        if !click.is_empty() {
                            click.extend(report(mode, cell, 0, true, Modifiers::default()));
                            let _ = s.input.send(Frame::Data(click));
                        }
                    }
                    self.show_terminal_keyboard(id);
                }
            }
            Gesture::Keyboard | Gesture::Tap { .. } if connected => {
                if let Gesture::Tap { x, y } = gesture
                    && s.screen.mouse_enabled(true)
                {
                    let mode = *s.screen.term.mode();
                    let cell = s.screen.mouse_cell(x, y);
                    let mut click = report(mode, cell, 0, false, Modifiers::default());
                    if !click.is_empty() {
                        click.extend(report(mode, cell, 0, true, Modifiers::default()));
                        let _ = s.input.send(Frame::Data(click));
                    }
                }
                self.show_terminal_keyboard(id);
            }
            Gesture::Keyboard | Gesture::Tap { .. } => {}
            Gesture::Select { x, y, start } => {
                if !start {
                    let height = s.screen.term.screen_lines() as f32 * s.screen.font.cell.height;
                    s.screen.scroll_for_edge(y, 0., height);
                }
                let (row, col) = s.screen.grid_position(x, y);
                if start {
                    s.screen.start_touch_selection(row, col);
                } else {
                    s.screen.extend_touch_selection(row, col);
                }
            }
            Gesture::AppDrag { action, x, y } => {
                let cell = s.screen.mouse_cell(x, y);
                let mode = *s.screen.term.mode();
                let bytes = match action {
                    0 => {
                        s.screen.term.selection = None;
                        if s.screen.mouse_enabled(connected) {
                            s.touch_mouse.begin(mode, cell)
                        } else {
                            Vec::new()
                        }
                    }
                    1 => s.touch_mouse.end(mode),
                    2 => s.touch_mouse.motion(mode, cell),
                    _ => return,
                };
                if !bytes.is_empty() {
                    let _ = s.input.send(Frame::Data(bytes));
                }
            }
            Gesture::MoveHandle { x, y, leading } => {
                let (row, col) = s.screen.grid_position(x, y);
                s.screen.move_selection_handle(leading, row, col);
            }
            Gesture::FinishSelection { copy } => {
                if copy
                    && let Some(text) = s.screen.selected_text().filter(|text| !text.is_empty())
                    && let Err(error) = gpui_mobile::packages::clipboard::set_text(&text)
                {
                    Toast::show(error, self.window, cx);
                }
                s.screen.term.selection = None;
            }
            Gesture::Paste => {
                if connected {
                    match gpui_mobile::packages::clipboard::get_text() {
                        Ok(Some(text)) => {
                            let bytes = s.screen.paste_bytes(&text);
                            s.screen.term.selection = None;
                            s.write_input(bytes);
                        }
                        Ok(None) => {}
                        Err(error) => Toast::show(error, self.window, cx),
                    }
                }
            }
            Gesture::Scroll { dy, x, y, fling } => {
                let mode = *s.screen.term.mode();
                let target = s.screen.wheel_target(connected, false);
                let cell = s.screen.font.cell;
                let steps = s.wheel.steps(target, point(0., dy / cell.height));
                if steps.1 == 0 {
                    return;
                }
                if target == WheelTarget::History {
                    s.screen.scroll(Scroll::Delta(steps.1));
                    let grid = s.screen.term.grid();
                    let at_edge = if steps.1 > 0 {
                        grid.display_offset() == grid.history_size()
                    } else {
                        grid.display_offset() == 0
                    };
                    if fling && at_edge {
                        let _ = activity_action(&self.android, ActivityAction::StopFling(id));
                    }
                } else {
                    let cell = s.screen.mouse_cell(x, y);
                    let bytes = wheel_input(target, mode, cell, steps, Modifiers::default());
                    if !bytes.is_empty() {
                        let _ = s.input.send(Frame::Data(bytes));
                    }
                }
            }
            Gesture::Zoom { factor, finished } => {
                self.apply_zoom(theme::Zoom::Pinch(factor), finished, cx);
            }
        }
    }
}
