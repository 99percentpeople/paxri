//! A native window with a tab strip in its caption or to the left of its active panel.
mod motion;
mod navigation;
mod sidebar;
mod state;
mod tabs;

use super::{Ui, focus::workspace_keyboard};
use paxri_ui::components::ScrollArea;
use crate::{
    chrome,
    theme::{BUTTON_HEIGHT, SPACE_1, SPACE_2, SPACE_3, SPACE_4, TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
pub(crate) use navigation::DockNavigation;
pub use sidebar::DockSettings;
pub use state::{DockDrag, DockPlacement, DockState};
pub use tabs::{DockTabs, tab, tab_close, tab_close_button};

const DEFAULT_SIDEBAR_WIDTH: Pixels = px(220.);
const TAB_MIN_WIDTH: Pixels = px(96.);
const TAB_MAX_WIDTH: Pixels = px(180.);

pub(crate) fn top_tab_height(w: &Window) -> Pixels {
    // Padding and the titlebar separator each snap to device pixels during layout.
    w.pixel_snap(px(chrome::TITLEBAR_HEIGHT)) - w.pixel_snap(px(1.)) - w.pixel_snap(SPACE_1) * 2.
}

#[derive(IntoElement)]
pub struct DockPanel {
    content: AnyElement,
    scroll: Option<(ElementId, ScrollHandle)>,
    navigation: Option<DockNavigation>,
    action: Option<AnyElement>,
}

impl DockPanel {
    pub fn fill(content: impl IntoElement) -> Self {
        Self {
            content: content.into_any_element(),
            scroll: None,
            navigation: None,
            action: None,
        }
    }

    pub(crate) fn with_action(mut self, action: Option<AnyElement>) -> Self {
        self.action = action;
        self
    }

    pub(crate) fn with_navigation(mut self, navigation: DockNavigation) -> Self {
        self.navigation = Some(navigation);
        self
    }

    pub fn scroll(
        id: impl Into<ElementId>,
        handle: ScrollHandle,
        content: impl IntoElement,
    ) -> Self {
        Self {
            content: content.into_any_element(),
            scroll: Some((id.into(), handle)),
            navigation: None,
            action: None,
        }
    }
}

impl RenderOnce for DockPanel {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let panel = div().flex_1().min_h_0().min_w_0();
        let content = match self.scroll {
            Some((id, handle)) => ScrollArea::new(
                id,
                div().p(SPACE_4)
                    .when(self.action.is_some(), |d| d.pb(paxri_ui::components::FLOATING_ACTION_CLEARANCE))
                    .child(self.content),
            )
            .with_handle(handle)
            .into_any_element(),
            None => panel
                .overflow_hidden()
                .child(self.content)
                .into_any_element(),
        };
        div().relative().min_w_0().min_h_0().flex_1().flex().flex_col().child(content)
            .when_some(self.action, |panel, action| panel.child(paxri_ui::components::floating_corner().child(action)))
    }
}

#[derive(IntoElement)]
pub struct DockLayout<K: Clone + PartialEq + 'static> {
    root: Div,
    title: AnyElement,
    actions: AnyElement,
    tabs: DockTabs<K>,
    panel: DockPanel,
    preview: Option<AnyElement>,
}

impl<K: Clone + PartialEq + 'static> DockLayout<K> {
    pub fn new(
        title: impl IntoElement,
        tabs: DockTabs<K>,
        panel: DockPanel,
        actions: impl IntoElement,
    ) -> Self {
        Self {
            root: workspace_keyboard(div()),
            title: title.into_any_element(),
            actions: actions.into_any_element(),
            tabs,
            panel,
            preview: None,
        }
    }

    /// Paint a proxy above the strip while its resting slot keeps its measured size.
    pub fn tab_drag(mut self, drag: Option<&DockDrag<K>>, face: impl FnOnce(&K) -> Div, cx: &App) -> Self {
        let landing = self.tabs.state.read(cx).motion.floating().filter(|_| !cx.reduce_motion());
        if self.tabs.len() > 1
            && let Some(page) = drag.map(|drag| &drag.page).or(landing)
        {
            self.preview = Some(tabs::preview(
                self.tabs.state.clone(), page.clone(), drag.cloned(), face(page),
            ).into_any_element());
            self.tabs.floating = Some(page.clone());
            self.tabs.drag = drag.cloned();
        }
        self
    }
}

impl<K: Clone + PartialEq + 'static> InteractiveElement for DockLayout<K> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.root.interactivity()
    }
}

impl<K: Clone + PartialEq + 'static> RenderOnce for DockLayout<K> {
    fn render(mut self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let ui = Ui::new(w, cx);
        let state = self.tabs.state.clone();
        let mut body = div().flex_1().min_h_0().min_w_0().flex();
        let mut caption = div().size_full();
        let settings = state.read(cx).settings();
        let top_strip = state.clone();
        let navigation = self.panel.navigation.take();
        let (leading, sidebar) = match settings.placement {
            DockPlacement::Top => (
                self.tabs.into_any_element(),
                navigation.map(|nav| nav.into_any_element()),
            ),
            DockPlacement::Left => {
                caption = caption
                    .flex()
                    .items_center()
                    .when(cfg!(target_os = "macos"), |row| {
                        // Center against the window regardless of the actions on the right.
                        row.w(w.viewport_size().width).flex_none().justify_center()
                    })
                    .when(!cfg!(target_os = "macos"), |row| row.px(SPACE_3))
                    .child(self.title);
                if let Some(nav) = navigation {
                    self.tabs = self.tabs.sidebar_content(nav);
                }
                (Empty.into_any_element(), Some(self.tabs.into_any_element()))
            }
        };
        let resize = sidebar
            .as_ref()
            .map(|_| sidebar::capture_resize(state.clone(), cx));
        if let Some(sidebar) = sidebar {
            let width = settings.width(w.viewport_size().width);
            body = body
                .relative()
                .child(div().w(width).h_full().flex_none().child(sidebar))
                .child(self.panel)
                .child(sidebar::divider(state.clone(), width, ui))
                .when(settings.placement == DockPlacement::Left, |body| {
                    body.on_children_prepainted(move |children, _, cx| {
                        if let Some(&strip) = children.first() {
                            state.update(cx, |dock, _| dock.zone = strip);
                        }
                    })
                });
        } else {
            body = body.child(self.panel);
        }
        let header = chrome::titlebar(ui, leading, caption, self.actions, w, cx)
            .when(settings.placement == DockPlacement::Top, |header| {
                header.on_children_prepainted(move |children, _, cx| {
                    if let [tabs, caption, actions, ..] = children.as_slice() {
                        top_strip.update(cx, |dock, _| {
                            dock.zone = tabs.union(caption);
                            dock.actions_right = actions.right();
                        });
                    }
                })
            });
        let content = self
            .root
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(ui.colors.canvas.background))
            .text_color(rgb(ui.colors.canvas.foreground))
            .child(header)
            .child(body.relative().children(super::Toast::overlay(w, cx)))
            .children(self.preview)
            .children(resize);
        chrome::frame(content, w)
    }
}
