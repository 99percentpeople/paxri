//! An owned native window for a form or a confirmation. The content model owns its draft.
use super::{ButtonVariant::Secondary, Ui, focus::workspace_keyboard, observe_window_focus};
use gpui::{prelude::*, *};
use paxri_ui::components::OverlayMotion;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogMode {
    Modal,
    Modeless,
}

pub(crate) enum DialogSuccess {
    Close,
    KeepOpen,
}

pub(crate) struct DialogContent {
    body: AnyElement,
    dismiss: &'static str,
    actions: Vec<AnyElement>,
}

impl DialogContent {
    pub(crate) fn new(body: impl IntoElement, dismiss: &'static str) -> Self {
        Self {
            body: body.into_any_element(),
            dismiss,
            actions: Vec::new(),
        }
    }

    pub(crate) fn action(mut self, button: impl IntoElement) -> Self {
        self.actions.push(button.into_any_element());
        self
    }
}

pub(crate) struct Dialog {
    title: &'static str,
    max_width: Pixels,
    owner: AnyWindowHandle,
    mode: DialogMode,
    focus: FocusHandle,
    scroll: ScrollHandle,
    content: Box<dyn Fn(Ui, &mut App) -> DialogContent>,
    _owner_lifetime: Subscription,
}

impl Dialog {
    fn child_of(
        owner: AnyWindowHandle,
        cx: &App,
        matches: impl Fn(&Self) -> bool,
    ) -> Option<WindowHandle<Self>> {
        cx.windows()
            .into_iter()
            .filter_map(|w| w.downcast::<Self>())
            .find(|w| w.read(cx).is_ok_and(|d| d.owner == owner && matches(d)))
    }

    pub(crate) fn modal_child(owner: AnyWindowHandle, cx: &App) -> Option<WindowHandle<Self>> {
        Self::child_of(owner, cx, |dialog| dialog.mode == DialogMode::Modal)
    }

    /// A dialog blocks input only in its owning workspace. Other windows stay interactive.
    pub(crate) fn guard_owner(content: impl IntoElement, owner: &mut Window, ui: Ui, cx: &mut App) -> Div {
        let root = div().relative().size_full().child(content);
        let child = Self::modal_child(owner.window_handle(), cx);
        let motion = owner.use_keyed_state("modal-backdrop", cx, |_, _| OverlayMotion::default());
        let progress = motion.update(cx, |motion, cx| {
            motion.set_open(child.is_some(), cx);
            motion.progress(owner, cx)
        });
        root.when_some(child, |root, child| {
            let activate = move |w: &mut Window, cx: &mut App| {
                w.prevent_default();
                cx.stop_propagation();
                let _ = child.update(cx, |_, w, _| w.activate_window());
            };
            root.capture_any_mouse_down(move |_, w, cx| activate(w, cx))
                .capture_key_down(move |_, w, cx| activate(w, cx))
        })
        .when_some(progress, |root, opacity| {
            root.child(
                deferred(
                    div()
                        .absolute()
                        .inset_0()
                        .when(child.is_some(), |layer| layer.occlude())
                        .bg(rgba(ui.colors.modal_overlay).opacity(opacity)),
                )
                .priority(2),
            )
        })
    }

    pub(crate) fn show_error(window: &Window, error: impl Into<String>, cx: &mut App) {
        super::Toast::show(error.into(), window.window_handle(), cx);
    }

    pub(crate) fn complete(
        handle: AnyWindowHandle,
        result: Result<(), String>,
        on_success: DialogSuccess,
        cx: &mut App,
    ) {
        match result {
            Err(error) => super::Toast::show(error, handle, cx),
            Ok(()) if matches!(on_success, DialogSuccess::Close) => {
                cx.defer(move |cx| {
                    let _ = handle.update(cx, |_, w, _| w.remove_window());
                });
            }
            Ok(()) => {}
        }
    }

    pub(crate) fn open<T: 'static>(
        parent: &mut Window,
        cx: &mut App,
        mode: DialogMode,
        title: &'static str,
        initial_size: Size<Pixels>,
        model: Entity<T>,
        initial_focus: Option<FocusHandle>,
        render: impl Fn(&T, Ui, &Context<T>) -> DialogContent + 'static,
    ) {
        // open_window draws synchronously. Finish the originating control's update first.
        parent.defer(cx, move |parent, cx| {
            let owner = parent.window_handle();
            if let Some(existing) = Self::modal_child(owner, cx)
                .or_else(|| Self::child_of(owner, cx, |d| d.title == title))
            {
                let _ = existing.update(cx, |_, w, _| w.activate_window());
                return;
            }
            let return_focus = parent.focused(cx);
            let display = parent.display(cx);
            let mut bounds = Bounds::centered_at(parent.bounds().center(), initial_size);
            if let Some(display) = &display {
                let screen = display.visible_bounds();
                bounds.size.width = bounds.size.width.min(screen.size.width);
                bounds.size.height = bounds.size.height.min(screen.size.height * 0.9);
                bounds.origin = bounds.origin.clamp(
                    &screen.origin,
                    &(screen.bottom_right() - point(bounds.size.width, bounds.size.height)),
                );
            }
            let options = WindowOptions {
                kind: WindowKind::Floating,
                // Win32 must attach the owner before showing the new top-level window.
                show: !cfg!(windows),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                display_id: display.map(|d| d.id()),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                window_decorations: Some(WindowDecorations::Client),
                is_resizable: false,
                is_minimizable: false,
                app_id: Some("paxri".into()),
                ..Default::default()
            };
            let result = cx.open_window_sync(options, |w, cx| {
                w.set_window_title(title);
                crate::theme::observe(w);
                attach(parent, w);
                #[cfg(target_os = "macos")]
                crate::chrome::hide_system_buttons(w);
                let child = w.window_handle();
                cx.new(|cx| {
                    let focus = cx.focus_handle();
                    observe_window_focus(w, &focus, cx);
                    w.focus(initial_focus.as_ref().unwrap_or(&focus), cx);
                    cx.observe(&model, |_, _, cx| cx.notify()).detach();
                    let lifetime = cx.on_window_closed(move |cx, closed| {
                        if closed == owner.window_id() {
                            let _ = child.update(cx, |_, w, _| w.remove_window());
                        }
                    });
                    cx.on_release(move |_, cx| {
                        cx.defer(move |cx| {
                            let _ = owner.update(cx, |_, w, cx| {
                                if mode == DialogMode::Modal && Self::modal_child(owner, cx).is_none() {
                                    #[cfg(windows)]
                                    enable_owner(w, true);
                                    w.activate_window();
                                    if let Some(focus) = return_focus {
                                        w.focus(&focus, cx);
                                    }
                                }
                                w.refresh();
                            });
                        });
                    })
                    .detach();
                    Self {
                        title,
                        max_width: initial_size.width,
                        owner,
                        mode,
                        focus,
                        scroll: ScrollHandle::new(),
                        content: Box::new(move |ui, cx| {
                            model.update(cx, |model, cx| render(model, ui, cx))
                        }),
                        _owner_lifetime: lifetime,
                    }
                })
            });
            match result {
                Ok(dialog) => {
                    #[cfg(windows)]
                    if mode == DialogMode::Modal {
                        enable_owner(parent, false);
                    }
                    let _ = dialog.update(cx, |_, w, _| w.activate_window());
                    parent.refresh();
                }
                Err(error) => {
                    let _ = parent.prompt(
                        PromptLevel::Critical,
                        "Could not open dialog",
                        Some(&error.to_string()),
                        &["Close"],
                        cx,
                    );
                }
            }
        });
    }
}

// Measure the natural body separately from the viewport. The actual title and
// footer heights include platform styling and any wrapped action buttons.
fn dialog_height(chrome: Pixels, body: Pixels, available: Pixels) -> Pixels {
    (chrome + body).ceil().min(available.floor())
}

fn dialog_resize(
    viewport: Size<Pixels>,
    max_width: Pixels,
    height: Pixels,
) -> Option<Size<Pixels>> {
    if viewport.width - max_width >= px(1.) {
        // Reflow at the capped width before using the measured body height.
        return Some(size(max_width, viewport.height));
    }
    ((height - viewport.height).abs() >= px(1.)).then(|| size(viewport.width.min(max_width), height))
}

impl Render for Dialog {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = Ui::new(w, cx);
        let parts = (self.content)(ui, cx);
        let footer = div()
            .w_full()
            .flex_none()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap_2()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(rgb(ui.colors.border))
            .child(
                ui.button(Secondary, "dialog-dismiss", parts.dismiss)
                    .on_click(crate::chrome::close_window),
            )
            .children(parts.actions);
        let max_width = self.max_width;
        let scroll = self.scroll.clone();
        let body = paxri_ui::components::ScrollArea::new(
            "dialog-content",
            div().child(div().w_full().p_4().child(parts.body)),
        ).with_handle(scroll.clone());
        let content = workspace_keyboard(div())
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .track_focus(&self.focus)
            .bg(rgb(ui.colors.canvas.background))
            .text_color(rgb(ui.colors.canvas.foreground))
            .child(crate::chrome::dialog_titlebar(self.title, ui))
            .child(div().relative().flex_1().min_h_0().flex().flex_col()
                .child(body)
                .children(super::Toast::overlay(w, cx)))
            .child(footer)
            .on_children_prepainted(move |_, w, cx| {
                // Win32 draws the hidden window at its system default size
                // before activation applies the requested dialog bounds.
                if !w.is_visible() { return; }
                let Some(body) = scroll.bounds_for_item(0) else { return };
                let Some(display) = w.display(cx) else { return };
                let screen = display.visible_bounds();
                let viewport = w.viewport_size();
                // Native resize leaves the top edge in place. Keep the footer on screen.
                let below = screen.bottom() - w.bounds().top() - px(12.);
                let available = (screen.size.height * 0.9).min(below.max(viewport.height));
                let chrome = viewport.height - scroll.bounds().size.height;
                let height = dialog_height(chrome, body.size.height, available);
                let width = max_width.min(screen.size.width);
                if let Some(target) = dialog_resize(viewport, width, height) {
                    w.defer(cx, move |w, _| {
                        if w.viewport_size() == viewport {
                            w.resize(target);
                        }
                    });
                }
            })
            .on_key_down(|e, w, cx| {
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    w.remove_window();
                }
            });
        content
    }
}

// GPUI sets the transient parent of Floating windows on Wayland and X11.
#[cfg(not(any(windows, target_os = "macos")))]
fn attach(_: &Window, _: &Window) {}

#[cfg(windows)]
fn enable_owner(w: &Window, enabled: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
    if let Ok(handle) = HasWindowHandle::window_handle(w)
        && let RawWindowHandle::Win32(handle) = handle.as_raw()
    {
        unsafe { EnableWindow(handle.hwnd.get() as _, enabled.into()) };
    }
}

#[cfg(windows)]
unsafe extern "system" fn dialog_frame(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wp: usize,
    lp: isize,
    id: usize,
    _: usize,
) -> isize {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::ScreenToClient,
        UI::{
            HiDpi::GetDpiForWindow,
            Shell::{DefSubclassProc, RemoveWindowSubclass},
            WindowsAndMessaging::{
                DefWindowProcW, GetClientRect, HTCAPTION, HTCLIENT, WM_NCDESTROY, WM_NCHITTEST,
                WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
            },
        },
    };
    // A fixed dialog has just two hit regions. Use this message's coordinates even
    // when the mouse hasn't moved since the window opened.
    unsafe {
        match msg {
            WM_NCHITTEST => {
                let mut p = POINT {
                    x: lp as i16 as i32,
                    y: (lp >> 16) as i16 as i32,
                };
                let mut client = RECT::default();
                if ScreenToClient(hwnd, &mut p) != 0 && GetClientRect(hwnd, &mut client) != 0 {
                    let scale = GetDpiForWindow(hwnd) as f32 / 96.;
                    let height = (crate::chrome::TITLEBAR_HEIGHT * scale).round() as i32;
                    let close_width = (crate::chrome::WINDOW_BUTTON_WIDTH * scale).round() as i32;
                    if (0..height).contains(&p.y) && (0..client.right - close_width).contains(&p.x)
                    {
                        return HTCAPTION as isize;
                    }
                    return HTCLIENT as isize;
                }
            }
            WM_NCLBUTTONDOWN if wp == HTCAPTION as usize => {
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            WM_NCLBUTTONDBLCLK if wp == HTCAPTION as usize => return 0,
            WM_NCDESTROY => {
                RemoveWindowSubclass(hwnd, Some(dialog_frame), id);
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

#[cfg(windows)]
fn attach(parent: &Window, child: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWLP_HWNDPARENT, GetWindowLongPtrW, SetWindowLongPtrW, WS_EX_APPWINDOW,
    };
    let hwnd = |w: &Window| match HasWindowHandle::window_handle(w).ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    };
    if let (Some(owner), Some(child)) = (hwnd(parent), hwnd(child)) {
        // Set an owner on the top-level dialog, so it moves through the Z order with its workspace.
        unsafe {
            let child = child as windows_sys::Win32::Foundation::HWND;
            SetWindowLongPtrW(child, GWLP_HWNDPARENT, owner);
            let style = GetWindowLongPtrW(child, GWL_EXSTYLE);
            SetWindowLongPtrW(child, GWL_EXSTYLE, style & !(WS_EX_APPWINDOW as isize));
            windows_sys::Win32::UI::Shell::SetWindowSubclass(child, Some(dialog_frame), 1, 0);
        }
    }
}

#[cfg(target_os = "macos")]
fn attach(parent: &Window, child: &Window) {
    use objc2_app_kit::{NSView, NSWindowOrderingMode};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let native = |w: &Window| {
        let RawWindowHandle::AppKit(h) = HasWindowHandle::window_handle(w).ok()?.as_raw() else {
            return None;
        };
        // GPUI's NSView belongs to this live window on the AppKit main thread.
        unsafe { h.ns_view.cast::<NSView>().as_ref() }.window()
    };
    if let (Some(owner), Some(child)) = (native(parent), native(child)) {
        unsafe {
            owner.addChildWindow_ordered(&child, NSWindowOrderingMode::Above);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{dialog_height, dialog_resize, px, size};

    #[test]
    fn update_dialog_reflows_at_its_own_width_before_fitting_height() {
        let wide = size(px(1440.), px(260.));
        let initial = size(px(460.), px(260.));
        let wrapped = size(px(460.), px(306.));
        assert_eq!(dialog_resize(wide, px(460.), px(166.)), Some(initial));
        assert_eq!(dialog_resize(initial, px(460.), wrapped.height), Some(wrapped));
        assert_eq!(dialog_resize(wrapped, px(460.), wrapped.height), None);
    }

    #[test]
    fn dialog_width_respects_smaller_screens_and_fractional_scaling() {
        let narrow = size(px(360.), px(220.));
        assert_eq!(dialog_resize(size(px(460.), px(220.)), px(360.), px(220.)), Some(narrow));
        assert_eq!(dialog_resize(narrow, px(460.), px(260.)), Some(size(px(360.), px(260.))));
        assert_eq!(dialog_resize(size(px(460.4), px(220.)), px(460.), px(220.5)), None);
    }

    #[test]
    fn dialog_fits_content_until_the_visible_height_limit() {
        let chrome = px(97.);
        let limit = px(600.);
        assert_eq!(dialog_height(chrome, px(65.2), limit), px(163.));
        assert_eq!(dialog_height(chrome, px(503.), limit), limit);
        assert_eq!(dialog_height(chrome, px(900.), limit), limit);
        assert_eq!(dialog_height(chrome + px(40.), px(65.), limit), px(202.));
    }
}
