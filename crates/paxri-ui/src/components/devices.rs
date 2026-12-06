use super::*;
use crate::connections::{latency_label, route::Route};
use crate::terminal::lifecycle::SessionStatus;
use paxri_config::DevicePlatform;
use paxri_core::connection::PeerConnection;

#[derive(Clone, Copy)]
pub struct DeviceCounts {
    pub sessions: Option<usize>,
    pub forwards: Option<usize>,
}

fn count_label(count: Option<usize>) -> String {
    count.map_or_else(|| "—".into(), |n| n.to_string())
}

impl Ui {
    pub fn local_device_footer(self, name: SharedString, status: Option<&'static str>) -> Div {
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
                    .when_some(status, |labels, status| labels.child(self.caption(status))),
            )
    }

    pub fn page_heading(
        self,
        icon: Icon,
        title: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
    ) -> Div {
        let title = single_line(div())
            .text_role(TextRole::PageTitle)
            .child(title.into());
        let detail = single_line(self.muted(subtitle.into())).w_full();
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(SPACE_3)
            .child(self.icon_tile(icon, 48., 25.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(title)
                    .child(detail),
            )
    }

    pub fn device_heading(
        self,
        badge: Option<Div>,
        name: SharedString,
        platform: DevicePlatform,
        id: Option<(&str, String)>,
    ) -> Div {
        let detail = match id {
            Some((id, display_id)) => single_line(self.muted(format!("{} · {display_id}", platform.label())))
                .w_full()
                .id("device-identity")
                .tooltip(tooltip(id.to_owned().into()))
                .into_any_element(),
            None => self.muted(platform.label()).into_any_element(),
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
            .child(self.icon_tile(Icon::device(platform), 48., 25.))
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

    pub fn section_heading(self, label: &'static str, count: usize) -> Div {
        div()
            .w_full()
            .min_w_0()
            .px_1()
            .flex()
            .items_center()
            .gap_2()
            .child(self.caption(label).font_weight(FontWeight::SEMIBOLD))
            .child(
                div()
                    .rounded_full()
                    .bg(rgb(self.colors.accent.background))
                    .text_color(rgb(self.colors.muted_foreground))
                    .px(px(7.))
                    .py(px(1.))
                    .text_role(TextRole::Badge)
                    .child(count.to_string()),
            )
    }

    /// Full-width connected device card for list pages (Android Devices).
    pub fn connected_device_card(
        self,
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
                    .bg(rgb(self.colors.accent.background))
                    .text_color(rgb(self.colors.muted_foreground))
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
            .child(route.badge(self));
        if !endpoint.is_empty() {
            route_line = route_line.child(
                self.caption(endpoint)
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
            .child(self.caption("Peer RTT"));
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
            .hover(|s| s.bg(rgb(self.colors.accent.background)))
            .focus_visible(|s| s.bg(rgb(self.colors.accent.background)))
            .on_click(on_click)
            .child(self.device_icon(platform))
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
                    .text_color(rgb(self.colors.muted_foreground))
                    .child(Icon::ChevronRight.draw(15.)),
            );
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .rounded(crate::theme::PANEL_RADIUS)
            .border_1()
            .border_color(rgb(self.colors.border))
            .bg(rgb(self.colors.card))
            .overflow_hidden()
            .child(button)
    }

    /// Clickable row inside the grouped Disconnected card on list pages (Android Devices).
    pub fn disconnected_device_row(
        self,
        id: impl Into<ElementId>,
        platform: DevicePlatform,
        name: SharedString,
        transitioning: bool,
        detail: String,
        divided: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        let dot = div()
            .size(px(6.))
            .rounded_full()
            .flex_none()
            .border_1()
            .border_color(rgb(if transitioning {
                self.colors.warning
            } else {
                self.colors.muted_foreground
            }))
            .when(transitioning, |dot| dot.bg(rgb(self.colors.warning)));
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
            .when(divided, |row| {
                row.border_t_1().border_color(rgb(self.colors.border))
            })
            .hover(|s| s.bg(rgb(self.colors.accent.background)))
            .focus_visible(|s| s.bg(rgb(self.colors.accent.background)))
            .on_click(on_click)
            .child(self.device_icon(platform).opacity(0.65))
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
                            .text_color(rgb(self.colors.muted_foreground))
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
                            .child(self.caption(detail).min_w_0().truncate()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(self.colors.muted_foreground))
                    .child(Icon::ChevronRight.draw(15.)),
            )
    }

    /// Compact device row for the narrow desktop sidebar: shows route badge and RTT when connected.
    pub fn sidebar_device_row(
        self,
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
                .child(
                    self.caption(rtt.clone())
                        .font(mono.clone())
                        .flex_none(),
                );
            let mut route_row = div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(5.))
                .child(route.badge(self));
            if paths.len() > 1 {
                route_row = route_row.child(self.caption(format!("+{}", paths.len() - 1)).flex_none());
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
            .leading(self.device_icon(platform));
            content.button(self, id, tip.into())
        } else {
            let label = format!("{name} · {} · {fallback_detail}", platform.label());
            let mut item = self.device_item(platform, name, online, fallback_detail);
            if !online {
                item = item.leading(self.device_icon(platform).opacity(0.65));
            }
            item.button(self, id, label.into())
        }
    }

    pub fn device_item(
        self,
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
            .border_color(rgb(self.colors.muted_foreground))
            .when(online, |dot| {
                dot.bg(rgb(self.colors.success))
                    .border_color(rgb(self.colors.success))
            });
        ListItem::new(name)
            .leading(self.device_icon(platform))
            .detail(detail)
            .detail_icon(dot)
    }

    pub fn device_row(
        self,
        id: impl Into<ElementId>,
        platform: DevicePlatform,
        name: SharedString,
        online: bool,
        detail: String,
    ) -> Button {
        let label = format!("{name} · {} · {detail}", platform.label());
        let item = self.device_item(platform, name, online, detail);
        #[cfg(target_os = "android")]
        let item = item.chevron(self);
        item.button(self, id, label.into())
    }

    pub fn counted_navigation_row(
        self, id: &'static str, icon: Icon, title: &'static str, count: Option<usize>,
    ) -> Button {
        let count = count_label(count);
        let label = format!("{title}: {count}").into();
        ListItem::new(title)
            .leading(icon.draw(18.))
            .trailing(div().flex().items_center().gap_2().text_role(TextRole::Body)
                .text_color(rgb(self.colors.muted_foreground)).child(count).child(Icon::ChevronRight.draw(14.)))
            .button(self, id, label)
    }
}

impl Ui {
    pub fn new_session_button(self) -> Button {
        self.floating_action("new-terminal-session", Icon::Terminal, "New session")
    }

    #[cfg(not(target_os = "android"))]
    pub fn end_session_button(self) -> Button {
        self.button(ButtonVariant::Ghost, "end-session", Icon::Stop.draw(14.))
            .icon_only()
            .tooltip(tooltip("End session".into()))
    }

    fn detail_nav_row(
        self,
        id: &'static str,
        icon: Icon,
        title: &'static str,
        count: Option<usize>,
        divided: bool,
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
            .when(divided, |row| {
                row.border_t_1().border_color(rgb(self.colors.border))
            })
            .hover(|s| s.bg(rgb(self.colors.accent.background)))
            .focus_visible(|s| s.bg(rgb(self.colors.accent.background)))
            .on_click(on_click)
            .child(self.icon_tile(icon, 32., 16.))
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
                            .bg(rgb(self.colors.accent.background))
                            .text_color(rgb(self.colors.muted_foreground))
                            .px(px(8.))
                            .py(px(1.))
                            .text_role(TextRole::Badge)
                            .child(count),
                    )
                    .child(
                        div()
                            .text_color(rgb(self.colors.muted_foreground))
                            .child(Icon::ChevronRight.draw(15.)),
                    ),
            )
    }

    pub fn device_detail_sections(
        self,
        connection: Div,
        counts: DeviceCounts,
        show_forwards: bool,
        open_sessions: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
        open_forwards: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Div {
        let nav_card = div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(crate::theme::PANEL_RADIUS)
            .border_1()
            .border_color(rgb(self.colors.border))
            .bg(rgb(self.colors.card))
            .overflow_hidden()
            .child(self.detail_nav_row(
                "device-sessions",
                Icon::Terminal,
                "Sessions",
                counts.sessions,
                false,
                open_sessions,
            ))
            .when(show_forwards, |card| {
                card.child(self.detail_nav_row(
                    "device-forwards",
                    Icon::Forward,
                    "Port forwarding",
                    counts.forwards,
                    true,
                    open_forwards,
                ))
            });
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(SPACE_4)
            .child(nav_card)
            .child(connection)
    }

    pub fn device_actions(
        self,
        id: impl Into<ElementId>,
        name: &str,
        reconnect: impl Fn(&mut Window, &mut App) + 'static,
        unpair: impl Fn(&mut Window, &mut App) + 'static,
    ) -> ActionsMenu {
        let menu = DropdownContent::new()
            .item("reconnect-device", Icon::Refresh.label("Reconnect"), reconnect)
            .separator()
            .item("unpair-device", Icon::Trash.label("Unpair device"), unpair);
        let menu = self.actions_menu(id, format!("Actions for {name}").into(), menu);
        #[cfg(target_os = "android")]
        let menu = menu.circular_trigger();
        menu
    }

    pub fn session_row(
        self,
        peer: &str,
        name: &str,
        key: paxri_control::terminal::managed::Key,
        title: SharedString,
        status: SessionStatus,
        divided: bool,
        actions: Option<ActionsMenu>,
        open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        let id = SharedString::from(format!("show-terminal-{peer}-{}-{}", key.number, key.nonce));
        let ended = status == SessionStatus::Ended;
        let dot = div().size(px(6.)).rounded_full().flex_none();
        let dot = match status {
            SessionStatus::Open => dot.bg(rgb(self.colors.success)),
            SessionStatus::Detached => dot.border_1().border_color(rgb(self.colors.success)),
            SessionStatus::Starting
            | SessionStatus::Attaching
            | SessionStatus::Reconnecting
            | SessionStatus::Stopping => dot.bg(rgb(self.colors.warning)),
            SessionStatus::Ended => dot
                .border_1()
                .border_color(rgb(self.colors.muted_foreground)),
        };
        let status_pill = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.))
            .rounded(px(5.))
            .bg(rgb(self.colors.accent.background))
            .px(px(6.))
            .py(px(1.))
            .text_role(TextRole::Badge)
            .when(ended, |pill| pill.text_color(rgb(self.colors.muted_foreground)))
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
            .when(divided, |row| {
                row.border_t_1().border_color(rgb(self.colors.border))
            })
            .hover(|s| s.bg(rgb(self.colors.accent.background)))
            .focus_visible(|s| s.bg(rgb(self.colors.accent.background)))
            .on_click(open)
            .child(
                self.icon_tile(Icon::Terminal, 34., 18.)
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
                            .when(ended, |text| text.text_color(rgb(self.colors.muted_foreground)))
                            .child(title),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(status_pill)
                            .child(self.caption(subtitle).min_w_0().truncate()),
                    ),
            )
            .when_some(actions, |row, actions| {
                row.child(div().flex_none().child(actions))
            })
    }

    pub fn grouped_card(self) -> Div {
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(crate::theme::PANEL_RADIUS)
            .border_1()
            .border_color(rgb(self.colors.border))
            .bg(rgb(self.colors.card))
            .overflow_hidden()
    }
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

impl DropdownContent {
    pub fn end_session(self, end: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.item("end-session", Icon::Stop.label("End session"), end)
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
