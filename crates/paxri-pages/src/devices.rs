//! Device cards, device detail sections, and session rows shared by desktop and Android.
use crate::connections::{latency_label, route::Route};
use crate::sessions::lifecycle::SessionStatus;
use gpui::{prelude::*, *};
use paxri_config::DevicePlatform;
use paxri_core::connection::PeerConnection;
use paxri_ui::components::{
    ActionsMenu, Button, DropdownContent, Icon, ListItem, Ui, single_line, tooltip,
};
use paxri_ui::theme::{BADGE_RADIUS, SPACE_2, SPACE_3, SPACE_4, TextRole, TypographyExt};

#[derive(Clone, Copy)]
pub struct DeviceCounts {
    pub sessions: Option<usize>,
    pub forwards: Option<usize>,
}

fn count_label(count: Option<usize>) -> String {
    count.map_or_else(|| "—".into(), |n| n.to_string())
}

pub fn local_device_footer(ui: Ui, name: SharedString, status: Option<&'static str>) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .child(Icon::device(DevicePlatform::current()).draw(18.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .child(single_line(div()).child(name))
                .when_some(status, |labels, status| labels.child(ui.caption(status))),
        )
}

pub fn device_heading(
    ui: Ui,
    badge: Option<Div>,
    name: SharedString,
    platform: DevicePlatform,
    id: Option<(&str, String)>,
) -> Div {
    let detail = match id {
        Some((id, display_id)) => single_line(ui.muted(format!("{} · {display_id}", platform.label())))
            .w_full()
            .id("device-identity")
            .tooltip(tooltip(id.to_owned().into()))
            .into_any_element(),
        None => ui.muted(platform.label()).into_any_element(),
    };
    let title = single_line(div())
        .text_role(TextRole::PageTitle)
        .id("device-heading")
        .tooltip(tooltip(name.clone()))
        .child(name);
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(SPACE_3)
        .child(ui.icon_tile(Icon::device(platform), 48., 25.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(SPACE_2)
                        .child(title)
                        .children(badge),
                )
                .child(detail),
        )
}

/// Full-width connected device card for list pages (Android Devices).
pub fn connected_device_card(
    ui: Ui,
    id: impl Into<ElementId>,
    platform: DevicePlatform,
    name: SharedString,
    paths: &[PeerConnection],
    mono: &Font,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let primary = &paths[0];
    let (route, _) = Route::selected(primary);
    let (_, endpoint, _) = route.labels();
    let route_summary = route.summary();
    let mut title_line = div()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .text_role(TextRole::Subtitle)
                .min_w_0()
                .truncate()
                .child(name.clone()),
        );
    if paths.len() > 1 {
        title_line = title_line.child(
            div()
                .flex_none()
                .rounded_full()
                .bg(rgb(ui.colors.accent.background))
                .text_color(rgb(ui.colors.muted_foreground))
                .px(px(6.))
                .py(px(1.))
                .text_role(TextRole::Badge)
                .child(format!("+{}", paths.len() - 1)),
        );
    }
    let mut route_line = div()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(route.badge(ui));
    if !endpoint.is_empty() {
        route_line = route_line.child(
            ui.caption(endpoint)
                .font(mono.clone())
                .min_w_0()
                .truncate()
                .text_ellipsis_middle(),
        );
    }
    let rtt = div()
        .flex_none()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(1.))
        .child(
            div()
                .text_role(TextRole::Label)
                .font(mono.clone())
                .child(latency_label(primary.rtt_ms)),
        )
        .child(ui.caption("Peer RTT"));
    let button = div()
        .id(id)
        .role(Role::Button)
        .aria_label(format!("{name}: {route_summary}"))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(12.))
        .py(px(12.))
        .hover(|s| s.bg(rgb(ui.colors.accent.background)))
        .focus_visible(|s| s.bg(rgb(ui.colors.accent.background)))
        .on_click(on_click)
        .child(ui.device_icon(platform))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(title_line)
                .child(route_line),
        )
        .child(rtt)
        .child(
            div()
                .flex_none()
                .text_color(rgb(ui.colors.muted_foreground))
                .child(Icon::ChevronRight.draw(15.)),
        );
    ui.card_list([button])
}

/// Clickable row inside the grouped Disconnected card on list pages (Android Devices).
pub fn disconnected_device_row(
    ui: Ui,
    id: impl Into<ElementId>,
    platform: DevicePlatform,
    name: SharedString,
    transitioning: bool,
    detail: String,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let dot = div()
        .size(px(6.))
        .rounded_full()
        .flex_none()
        .border_1()
        .border_color(rgb(if transitioning {
            ui.colors.warning
        } else {
            ui.colors.muted_foreground
        }))
        .when(transitioning, |dot| dot.bg(rgb(ui.colors.warning)));
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(format!("{name} · {detail}"))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(12.))
        .py(px(10.))
        .hover(|s| s.bg(rgb(ui.colors.accent.background)))
        .focus_visible(|s| s.bg(rgb(ui.colors.accent.background)))
        .on_click(on_click)
        .child(ui.device_icon(platform).opacity(0.65))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_role(TextRole::Subtitle)
                        .text_color(rgb(ui.colors.muted_foreground))
                        .min_w_0()
                        .truncate()
                        .child(name),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(dot)
                        .child(ui.caption(detail).min_w_0().truncate()),
                ),
        )
        .child(
            div()
                .flex_none()
                .text_color(rgb(ui.colors.muted_foreground))
                .child(Icon::ChevronRight.draw(15.)),
        )
}

/// Compact device row for the narrow desktop sidebar: shows route badge and RTT when connected.
#[allow(clippy::too_many_arguments)]
pub fn sidebar_device_row(
    ui: Ui,
    id: impl Into<ElementId>,
    platform: DevicePlatform,
    name: SharedString,
    paths: &[PeerConnection],
    online: bool,
    fallback_detail: String,
    mono: &Font,
) -> Button {
    if let Some(primary) = paths.first() {
        let (route, _) = Route::selected(primary);
        let route_summary = route.summary();
        let rtt = latency_label(primary.rtt_ms);
        let title_row = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .text_role(TextRole::Subtitle)
                    .min_w_0()
                    .truncate()
                    .child(name.clone()),
            )
            .child(ui.caption(rtt.clone()).font(mono.clone()).flex_none());
        let mut route_row = div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(5.))
            .child(route.badge(ui));
        if paths.len() > 1 {
            route_row = route_row.child(ui.caption(format!("+{}", paths.len() - 1)).flex_none());
        }
        let tip = format!("{name} · {} · {route_summary} · {rtt}", platform.label());
        let content = ListItem::custom(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(title_row)
                .child(route_row),
        )
        .leading(ui.device_icon(platform));
        content.button(ui, id, tip.into())
    } else {
        let label = format!("{name} · {} · {fallback_detail}", platform.label());
        let mut item = device_item(ui, platform, name, online, fallback_detail);
        if !online {
            item = item.leading(ui.device_icon(platform).opacity(0.65));
        }
        item.button(ui, id, label.into())
    }
}

pub fn device_item(
    ui: Ui,
    platform: DevicePlatform,
    name: SharedString,
    online: bool,
    detail: String,
) -> ListItem {
    let dot = div()
        .size(px(7.))
        .rounded_full()
        .flex_none()
        .border_1()
        .border_color(rgb(ui.colors.muted_foreground))
        .when(online, |dot| {
            dot.bg(rgb(ui.colors.success))
                .border_color(rgb(ui.colors.success))
        });
    ListItem::new(name)
        .leading(ui.device_icon(platform))
        .detail(detail)
        .detail_icon(dot)
}

pub fn new_session_button(ui: Ui) -> Button {
    ui.floating_action("new-terminal-session", Icon::Terminal, "New session")
}

#[cfg(not(target_os = "android"))]
pub fn end_session_button(ui: Ui) -> Button {
    ui.button(
        paxri_ui::components::ButtonVariant::Ghost,
        "end-session",
        Icon::Stop.draw(14.),
    )
    .icon_only()
    .tooltip(tooltip("End session".into()))
}

fn detail_nav_row(
    ui: Ui,
    id: &'static str,
    icon: Icon,
    title: &'static str,
    count: Option<usize>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let count = count_label(count);
    let label = format!("{title}: {count}");
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(SPACE_3)
        .px(px(14.))
        .py(px(11.))
        .hover(|s| s.bg(rgb(ui.colors.accent.background)))
        .focus_visible(|s| s.bg(rgb(ui.colors.accent.background)))
        .on_click(on_click)
        .child(ui.icon_tile(icon, 32., 16.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_role(TextRole::Subtitle)
                .truncate()
                .child(title),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .rounded_full()
                        .bg(rgb(ui.colors.accent.background))
                        .text_color(rgb(ui.colors.muted_foreground))
                        .px(px(8.))
                        .py(px(1.))
                        .text_role(TextRole::Badge)
                        .child(count),
                )
                .child(
                    div()
                        .text_color(rgb(ui.colors.muted_foreground))
                        .child(Icon::ChevronRight.draw(15.)),
                ),
        )
}

const DETAIL_PADDING: Pixels = px(14.);
const DETAIL_ICON: f32 = 32.;

pub(crate) fn detail_indent() -> Pixels {
    DETAIL_PADDING + px(DETAIL_ICON) + SPACE_3
}

pub(crate) fn detail_header(
    ui: Ui,
    icon: Icon,
    title: &'static str,
    link: impl IntoElement,
    trailing: impl IntoElement,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(SPACE_3)
        .pl(DETAIL_PADDING)
        .pr_1()
        .py_2()
        .child(ui.icon_tile(icon, DETAIL_ICON, 16.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .items_start()
                .child(div().text_role(TextRole::Subtitle).child(title))
                .child(link),
        )
        .child(trailing)
}

pub(crate) fn detail_action(ui: Ui, id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1()
        .min_h(px(if cfg!(target_os = "android") { 32. } else { 24. }))
        .text_role(TextRole::Caption)
        .text_color(rgb(ui.colors.muted_foreground))
        .hover(|s| s.text_color(rgb(ui.colors.canvas.foreground)))
        .focus_visible(|s| s.text_color(rgb(ui.colors.canvas.foreground)))
}

pub(crate) fn detail_link(ui: Ui, id: &'static str, label: &'static str) -> Stateful<Div> {
    detail_action(ui, id, label)
        .child(label)
        .child(Icon::ArrowUpRight.draw(13.))
}

pub fn device_detail_sections(
    ui: Ui,
    connection: Div,
    permissions: Option<Stateful<Div>>,
    counts: DeviceCounts,
    show_forwards: bool,
    open_sessions: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    open_forwards: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let mut rows = vec![detail_nav_row(
        ui,
        "device-sessions",
        Icon::Terminal,
        "Sessions",
        counts.sessions,
        open_sessions,
    )];
    if show_forwards {
        rows.push(detail_nav_row(
            ui,
            "device-forwards",
            Icon::Forward,
            "Port forwarding",
            counts.forwards,
            open_forwards,
        ));
    }
    let nav_card = ui.card_list(rows);
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(SPACE_4)
        .child(nav_card)
        .children(permissions)
        .child(connection)
}

pub fn device_actions(
    ui: Ui,
    id: impl Into<ElementId>,
    name: &str,
    reconnect: impl Fn(&mut Window, &mut App) + 'static,
    unpair: impl Fn(&mut Window, &mut App) + 'static,
) -> ActionsMenu {
    let menu = DropdownContent::new()
        .item("reconnect-device", Icon::Refresh.label("Reconnect"), reconnect)
        .separator()
        .item("unpair-device", Icon::Trash.label("Unpair device"), unpair);
    let menu = ui.actions_menu(id, format!("Actions for {name}").into(), menu);
    #[cfg(target_os = "android")]
    let menu = menu.circular_trigger();
    menu
}

#[allow(clippy::too_many_arguments)]
pub fn session_row(
    ui: Ui,
    peer: &str,
    name: &str,
    key: paxri_control::terminal::managed::Key,
    title: SharedString,
    status: SessionStatus,
    actions: Option<ActionsMenu>,
    open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let id = SharedString::from(format!("show-terminal-{peer}-{}-{}", key.number, key.nonce));
    let ended = status == SessionStatus::Ended;
    let dot = div().size(px(6.)).rounded_full().flex_none();
    let dot = match status {
        SessionStatus::Open => dot.bg(rgb(ui.colors.success)),
        SessionStatus::Detached => dot.border_1().border_color(rgb(ui.colors.success)),
        SessionStatus::Starting
        | SessionStatus::Attaching
        | SessionStatus::Reconnecting
        | SessionStatus::Stopping => dot.bg(rgb(ui.colors.warning)),
        SessionStatus::Ended => dot
            .border_1()
            .border_color(rgb(ui.colors.muted_foreground)),
    };
    let status_pill = div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.))
        .rounded(BADGE_RADIUS)
        .bg(rgb(ui.colors.accent.background))
        .px(px(6.))
        .py(px(1.))
        .text_role(TextRole::Badge)
        .when(ended, |pill| pill.text_color(rgb(ui.colors.muted_foreground)))
        .child(dot)
        .child(status.label());
    let subtitle = if title.as_ref() == name {
        format!("#{}", key.number)
    } else {
        format!("{name} · #{}", key.number)
    };
    let label = format!("{title} · {}", session_detail(title.as_ref(), name, key.number, status));
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(12.))
        .py(px(11.))
        .hover(|s| s.bg(rgb(ui.colors.accent.background)))
        .focus_visible(|s| s.bg(rgb(ui.colors.accent.background)))
        .on_click(open)
        .child(
            ui.icon_tile(Icon::Terminal, 34., 18.)
                .when(ended, |icon| icon.opacity(0.55)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    single_line(div())
                        .text_role(TextRole::Subtitle)
                        .when(ended, |text| text.text_color(rgb(ui.colors.muted_foreground)))
                        .child(title),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(status_pill)
                        .child(ui.caption(subtitle).min_w_0().truncate()),
                ),
        )
        .when_some(actions, |row, actions| {
            row.child(div().flex_none().child(actions))
        })
}

pub fn end_session_item(
    menu: DropdownContent,
    end: impl Fn(&mut Window, &mut App) + 'static,
) -> DropdownContent {
    menu.item("end-session", Icon::Stop.label("End session"), end)
}

fn session_detail(
    title: &str,
    device_name: &str,
    number: usize,
    status: SessionStatus,
) -> String {
    if title == device_name {
        format!("#{number} · {}", status.label())
    } else {
        format!("{device_name} · #{number} · {}", status.label())
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionStatus, session_detail};

    #[test]
    fn session_detail_omits_duplicate_device_name_when_title_matches() {
        assert_eq!(
            session_detail("Studio", "Studio", 1, SessionStatus::Open),
            "#1 · Open"
        );
        assert_eq!(
            session_detail("vim", "Studio", 2, SessionStatus::Detached),
            "Studio · #2 · Detached"
        );
        assert_eq!(
            session_detail("Studio 2", "Studio", 2, SessionStatus::Ended),
            "Studio · #2 · Ended"
        );
    }
}
