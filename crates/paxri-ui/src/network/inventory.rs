use super::{NetworkOverview, directory_state, routes};
use crate::{
    components::{Button, Icon, Ui},
    connections::{
        latency_label,
        route::{Route, copy_address},
    },
    theme::{TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
use paxri_core::connection::{EgressRoute, PathKind, unix_time_ms};

impl NetworkOverview<'_> {
    pub(super) fn inventory(&self, ui: Ui, refresh: Option<Button>) -> Div {
        let nodes = routes::collect(self);
        let mut list = div().w_full().min_w_0().flex().flex_col().pl_2();
        if nodes.is_empty() {
            list = list.child(ui.caption("No route nodes.").py_2());
        }
        for (route, row) in nodes {
            list = list.child(node_entry(ui, route, row));
        }
        if let Some(directory) = self.directory {
            let heading = div()
                .min_w_0()
                .mt_3()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_role(TextRole::Subtitle)
                        .child("Node directories"),
                )
                .children(refresh);
            list = list.child(heading);
            let now = unix_time_ms();
            for source in &directory.sources {
                let url = &source.url;
                let location = &url[url::Position::BeforeHost..url::Position::AfterPath];
                let title = location.trim_end_matches('/');
                let header = label(
                    title,
                    ui.caption(directory_state(source, now))
                        .when(source.error.is_some() && !source.fetching, |s| {
                            s.text_color(rgb(ui.colors.warning))
                        }),
                );
                list = list.child(InventoryEntry {
                    id: format!("network-directory-{url}").into(),
                    header,
                    details: vec![field(ui, 0, "Directory URL".into(), url.to_string())],
                });
            }
            if directory.sources.is_empty() {
                list = list.child(ui.caption("No active node directories.").py_2());
            }
        }
        list
    }
}

fn node_entry(ui: Ui, route: Route, row: routes::Row<'_>) -> InventoryEntry {
    let (kind, endpoint, transport) = route.labels();
    let title = if endpoint.is_empty() { kind } else { &endpoint };
    let mut meta = div().min_w_0().flex().flex_wrap().items_center().gap_x_2();
    if !endpoint.is_empty() {
        meta = meta.child(ui.caption(match transport {
            Some(carrier) => format!("{kind} {carrier}"),
            None => kind.to_owned(),
        }));
    }
    let mut fields = route.fields();
    let mut details = Vec::new();
    let mut metric = None;
    if let Some(probe) = row.probe {
        meta = meta.child(ui.caption(probe.state));
        metric = Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .items_end()
                .child(
                    div()
                        .text_role(TextRole::Label)
                        .child(latency_label(probe.rtt)),
                )
                .child(ui.caption("Node RTT")),
        );
        if let Some(rtts) = probe.routes {
            for (name, egress, ms) in [
                ("System", EgressRoute::System, rtts.system_ms),
                ("Bypass", EgressRoute::Bypass, rtts.bypass_ms),
            ] {
                let selected = rtts.selected == Some(egress);
                let value = format!(
                    "{name}   {}{}",
                    latency_label(ms),
                    if selected { "  ✓" } else { "" }
                );
                details.push(
                    ui.caption(value)
                        .when(selected, |s| s.text_color(rgb(ui.colors.success))),
                );
            }
        }
    }
    let mut summary = label(title, meta);
    let pending = matches!(route, Route::Other(PathKind::Selecting, _));
    for path in row.peers {
        let state = if pending {
            "Pending"
        } else if path.selected {
            "In use"
        } else {
            "Standby"
        };
        summary = summary.child(
            div()
                .min_w_0()
                .flex()
                .flex_wrap()
                .gap_x_2()
                .child(
                    ui.caption(state)
                        .when(path.selected, |s| s.text_color(rgb(ui.colors.success))),
                )
                .child(
                    ui.caption(path.device.clone())
                        .min_w_0()
                        .max_w_full()
                        .truncate(),
                ),
        );
        let mut peer = div().min_w_0().flex().flex_wrap().gap_x_2().child(
            div()
                .text_role(TextRole::Label)
                .min_w_0()
                .max_w_full()
                .child(path.device.clone()),
        );
        if !path.protocol.is_empty() {
            peer = peer.child(ui.caption(path.protocol.to_owned()));
        }
        if !pending {
            peer = peer.child(ui.caption(format!("Peer RTT  {}", latency_label(path.rtt))));
        }
        details.push(peer);
        if let Some(address) = path.allocation {
            let name = format!(
                "Remote TURN allocation for {} ({})",
                path.device, path.protocol
            );
            fields.push((name, address.to_owned()));
        }
    }
    details.extend(
        fields
            .into_iter()
            .enumerate()
            .map(|(i, (name, value))| field(ui, i, name, value)),
    );
    InventoryEntry {
        id: format!("network-route-{route:?}").into(),
        header: div()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .child(summary.flex_1())
            .children(metric),
        details,
    }
}

fn label(title: &str, meta: Div) -> Div {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_ellipsis_middle()
                .text_role(TextRole::Subtitle)
                .child(title.to_owned()),
        )
        .child(meta)
}

fn field(ui: Ui, i: usize, name: String, value: String) -> Div {
    let copy = copy_address(ui, ("inventory-copy", i), &name, value.clone());
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(ui.caption(name))
                .child(div().min_w_0().text_role(TextRole::Body).child(value)),
        )
        .child(copy)
}

#[derive(IntoElement)]
struct InventoryEntry {
    id: SharedString,
    header: Div,
    details: Vec<Div>,
}

impl RenderOnce for InventoryEntry {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = Ui::new(window, cx).colors;
        let row = div()
            .id(self.id.clone())
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(rgb(colors.border));
        let header = div()
            .w_full()
            .min_w_0()
            .min_h(px(42.))
            .py_2()
            .flex()
            .items_center()
            .gap_2()
            .child(self.header.flex_1().min_w_0());
        if self.details.is_empty() {
            return row.child(header);
        }
        let expanded = window.use_keyed_state(self.id, cx, |_, _| false);
        let open = *expanded.read(cx);
        let toggle = header
            .id("toggle-node")
            .role(Role::Button)
            .aria_expanded(open)
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .border_1()
            .border_color(transparent_black())
            .focus_visible(|s| s.border_color(rgb(colors.ring)))
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(colors.muted_foreground))
                    .child(
                        if open {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        }
                        .draw(15.),
                    ),
            )
            .on_click(move |_, _, cx| {
                expanded.update(cx, |open, cx| {
                    *open = !*open;
                    cx.notify();
                })
            });
        row.child(toggle).when(open, |row| {
            row.child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .ml_1()
                    .pl_3()
                    .mb_3()
                    .border_l_2()
                    .border_color(rgb(colors.border))
                    .children(self.details),
            )
        })
    }
}
