use super::{
    NetworkOverview, NodeFilter, NodeUsageFilter, directory_state, matches_query,
    page::NodeFilters, routes,
};
use crate::{
    components::{Button, Icon, ListState, Ui},
    connections::{
        latency_label,
        route::{Route, copy_address},
    },
    theme::{CONTROL_RADIUS, PANEL_RADIUS, TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
use paxri_core::connection::{EgressRoute, PathKind, unix_time_ms};

impl NetworkOverview<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn inventory(
        &self,
        ui: Ui,
        mono: &Font,
        compact: bool,
        mut refresh: Option<Button>,
        nodes: routes::Nodes<'_>,
        filters: &NodeFilters,
        query: &str,
    ) -> (Div, usize, usize) {
        let mut list = div().w_full().min_w_0().flex().flex_col().gap_2().pt_1();
        let mut matches = 0;
        let total = nodes.total + self.directory.map_or(0, |d| d.sources.len());
        if filters.kind != NodeFilter::Directories {
            for (route, row) in nodes.rows {
                if !matches_node(filters.kind, filters.usage, query, &route, &row) {
                    continue;
                }
                matches += 1;
                list = list.child(node_entry(ui, mono, compact, route, row));
            }
        }
        if filters.device.is_none()
            && filters.usage == NodeUsageFilter::All
            && matches!(filters.kind, NodeFilter::All | NodeFilter::Directories)
            && let Some(directory) = self.directory
        {
            let now = unix_time_ms();
            let mut dir_entries = Vec::new();
            for source in &directory.sources {
                let state = directory_state(source, now);
                if !matches_query(query, || format!("directory {} {state}", source.url)) {
                    continue;
                }
                matches += 1;
                let url = &source.url;
                let location = &url[url::Position::BeforeHost..url::Position::AfterPath];
                let title = location.trim_end_matches('/');
                let has_error = source.error.is_some() && !source.fetching;
                let dot = div()
                    .size(px(5.))
                    .rounded_full()
                    .flex_none()
                    .bg(rgb(if has_error {
                        ui.colors.warning
                    } else if source.fetching {
                        ui.colors.muted_foreground
                    } else {
                        ui.colors.success
                    }));
                let meta = div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(dot)
                    .child(
                        ui.caption(state)
                            .when(has_error, |s| s.text_color(rgb(ui.colors.warning))),
                    );
                dir_entries.push(InventoryEntry {
                    id: format!("network-directory-{url}").into(),
                    compact,
                    header: label(title, meta, None),
                    details: vec![field(ui, mono, compact, 0, "Directory URL".into(), url.to_string())],
                });
            }
            if !dir_entries.is_empty() {
                let heading = div()
                    .w_full()
                    .min_w_0()
                    .pt_2()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(ui.section_heading("Node directories", dir_entries.len())),
                    )
                    .children(refresh.take());
                list = list.child(heading).children(dir_entries);
            }
        }
        if matches == 0 {
            let state = if self.peers.is_none()
                && self.directory.is_none()
                && self.relays.is_none()
                && self.turn_probes.is_none()
                && self.configured_turn.is_none()
            {
                ListState::empty(Icon::Globe, "Live node data unavailable.")
            } else if !query.is_empty()
                || filters.kind != NodeFilter::All
                || filters.usage != NodeUsageFilter::All
                || filters.device.is_some()
            {
                ListState::filtered("No matching nodes or directories")
            } else {
                ListState::empty(Icon::Globe, "No nodes or directories")
            };
            list = list.child(state.render(ui));
        }
        (list, matches, total)
    }
}

fn matches_node(
    filter: NodeFilter,
    usage: NodeUsageFilter,
    query: &str,
    route: &Route,
    row: &routes::Row<'_>,
) -> bool {
    let usage_matches = match usage {
        NodeUsageFilter::All => true,
        NodeUsageFilter::Used => !row.peers.is_empty(),
        NodeUsageFilter::InUse => row.peers.iter().any(|p| p.selected),
    };
    if !usage_matches {
        return false;
    }
    let kind = match route {
        Route::Direct(..) | Route::Other(PathKind::Direct, _) => NodeFilter::Direct,
        Route::Relay(_) | Route::Other(PathKind::Relay, _) => NodeFilter::Relay,
        Route::Turn(_) | Route::Other(PathKind::Turn, _) => NodeFilter::Turn,
        Route::Other(..) => NodeFilter::All,
    };
    (filter == NodeFilter::All || filter == kind)
        && matches_query(query, || {
            let mut fields = vec![route.summary()];
            fields.extend(route.fields().into_iter().map(|(_, value)| value));
            if let Some(probe) = &row.probe {
                fields.push(probe.state.to_owned());
            }
            for path in &row.peers {
                let state = if matches!(route, Route::Other(PathKind::Selecting, _)) {
                    "Pending"
                } else if path.selected {
                    "In use"
                } else {
                    "Standby"
                };
                fields.push(format!(
                    "{} {} {state} {}",
                    path.device,
                    path.protocol,
                    path.allocation.unwrap_or_default()
                ));
            }
            fields.join(" ")
        })
}

fn node_entry(
    ui: Ui,
    mono: &Font,
    compact: bool,
    route: Route,
    row: routes::Row<'_>,
) -> InventoryEntry {
    let (kind, endpoint, _) = route.labels();
    let title = if endpoint.is_empty() { kind } else { &endpoint };
    let mut meta = div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(6.));
    let active = row.peers.iter().any(|p| p.selected);
    let probe_failed = row
        .probe
        .as_ref()
        .is_some_and(|p| matches!(p.state, "Unreachable" | "No reply"));
    if !endpoint.is_empty() {
        let dot_color = if active {
            ui.colors.success
        } else if probe_failed {
            ui.colors.warning
        } else {
            ui.colors.muted_foreground
        };
        let badge = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.))
            .rounded(px(5.))
            .bg(rgb(ui.colors.accent.background))
            .px(px(6.))
            .py(px(1.))
            .text_role(TextRole::Badge)
            .child(div().size(px(5.)).rounded_full().bg(rgb(dot_color)))
            .child(route.tag());
        meta = meta.child(badge);
    }
    let mut fields = route.fields();
    let mut details = Vec::new();
    let metric = row.latency(&route).map(|(label, ms)| {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(1.))
            .child(
                div()
                    .text_role(TextRole::Label)
                    .font(mono.clone())
                    .child(latency_label(ms)),
            )
            .child(ui.caption(label))
    });
    if let Some(probe) = row.probe {
        meta = meta.child(
            ui.caption(probe.state)
                .when(probe_failed, |s| s.text_color(rgb(ui.colors.warning))),
        );
        if let Some(rtts) = probe.routes {
            let mut egress_list = div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(ui.caption("Local probes").font_weight(FontWeight::SEMIBOLD));
            for (name, egress, ms) in [
                ("System", EgressRoute::System, rtts.system_ms),
                ("Bypass", EgressRoute::Bypass, rtts.bypass_ms),
            ] {
                let selected = rtts.selected == Some(egress);
                let value = format!("{}{}", latency_label(ms), if selected { "  ✓" } else { "" });
                egress_list = egress_list.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .rounded(CONTROL_RADIUS)
                        .bg(rgb(ui.colors.accent.background))
                        .px(px(9.))
                        .py(px(6.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().text_role(TextRole::Badge).child(name))
                        .child(
                            ui.caption(value)
                                .font(mono.clone())
                                .when(selected, |s| s.text_color(rgb(ui.colors.success))),
                        ),
                );
            }
            details.push(egress_list);
        }
    }
    let mut summary = label(title, meta, (!endpoint.is_empty()).then_some(mono));
    let pending = matches!(route, Route::Other(PathKind::Selecting, _));
    if !row.peers.is_empty() {
        let mut peer_section = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(ui.caption("Connections").font_weight(FontWeight::SEMIBOLD));
        for path in row.peers {
            let state = if pending {
                "Pending"
            } else if path.selected {
                "In use"
            } else {
                "Standby"
            };
            let dot = div()
                .size(px(5.))
                .rounded_full()
                .flex_none()
                .bg(rgb(if path.selected {
                    ui.colors.success
                } else if pending {
                    ui.colors.warning
                } else {
                    ui.colors.muted_foreground
                }));
            summary = summary.child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(dot)
                    .child(
                        ui.caption(state)
                            .flex_none()
                            .when(path.selected, |s| {
                                s.text_color(rgb(ui.colors.canvas.foreground))
                                    .font_weight(FontWeight::MEDIUM)
                            }),
                    )
                    .child(
                        ui.caption(path.device.clone())
                            .min_w_0()
                            .max_w_full()
                            .truncate(),
                    ),
            );
            let mut left = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_2()
                .child(div().text_role(TextRole::Badge).child(path.device.clone()));
            if !path.protocol.is_empty() {
                left = left.child(ui.caption(path.protocol.to_owned()));
            }
            let mut peer_row = div()
                .w_full()
                .min_w_0()
                .rounded(CONTROL_RADIUS)
                .bg(rgb(ui.colors.accent.background))
                .px(px(9.))
                .py(px(6.))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(left);
            if !pending {
                peer_row = peer_row.child(
                    ui.caption(latency_label(path.rtt))
                        .font(mono.clone())
                        .flex_none(),
                );
            }
            peer_section = peer_section.child(peer_row);
            if let Some(address) = path.allocation {
                let name = format!(
                    "Remote TURN allocation for {} ({})",
                    path.device, path.protocol
                );
                fields.push((name, address.to_owned()));
            }
        }
        details.push(peer_section);
    }
    if !fields.is_empty() {
        let mut field_list = div().w_full().min_w_0().flex().flex_col().gap_2();
        for (i, (name, value)) in fields.into_iter().enumerate() {
            field_list = field_list.child(field(ui, mono, compact, i, name, value));
        }
        details.push(field_list);
    }
    InventoryEntry {
        id: format!("network-route-{route:?}").into(),
        compact,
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

fn label(title: &str, meta: Div, mono: Option<&Font>) -> Div {
    let mut heading = div()
        .min_w_0()
        .truncate()
        .text_ellipsis_middle()
        .text_role(TextRole::Subtitle)
        .child(title.to_owned());
    if let Some(mono) = mono {
        heading = heading.font(mono.clone());
    }
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(heading)
        .child(meta)
}

fn field(ui: Ui, mono: &Font, compact: bool, i: usize, name: String, value: String) -> Div {
    let copy = copy_address(ui, ("inventory-copy", i), &name, value.clone());
    let copy = if compact { copy } else { copy.max_height(px(26.)) };
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(ui.caption(name))
                .child(
                    div()
                        .min_w_0()
                        .text_role(TextRole::Caption)
                        .font(mono.clone())
                        .child(value),
                ),
        )
        .child(copy)
}

#[derive(IntoElement)]
struct InventoryEntry {
    id: SharedString,
    compact: bool,
    header: Div,
    details: Vec<Div>,
}

impl RenderOnce for InventoryEntry {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = Ui::new(window, cx).colors;
        let pad_x = px(if self.compact { 12. } else { 14. });
        let card = div()
            .id(self.id.clone())
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(PANEL_RADIUS)
            .border_1()
            .border_color(rgb(colors.border))
            .bg(rgb(colors.card))
            .overflow_hidden();
        let header = div()
            .w_full()
            .min_w_0()
            .px(pad_x)
            .py(px(11.))
            .flex()
            .items_center()
            .gap_2()
            .child(self.header.flex_1().min_w_0());
        if self.details.is_empty() {
            return card.child(header);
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
            .hover(|s| s.bg(rgb(colors.accent.background)))
            .focus_visible(|s| s.bg(rgb(colors.accent.background)))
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
        card.child(toggle).when(open, |card| {
            card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px(pad_x)
                    .py(px(12.))
                    .border_t_1()
                    .border_color(rgb(colors.border))
                    .children(self.details),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{NodeFilter, NodeUsageFilter, Route, matches_node, matches_query, routes};

    #[test]
    fn type_and_search_terms_match_the_same_row() {
        let row = routes::Row { peers: vec![routes::Use {
            device: "Z Flip3".into(), allocation: Some("192.0.2.9:4500"),
            protocol: "Shared connection", selected: false, rtt: Some(40),
        }], ..Default::default() };
        let route = Route::Turn("turn:Example.org:3478?transport=udp".parse().unwrap());
        assert!(matches_node(NodeFilter::Turn, NodeUsageFilter::All, "flip3 udp 3478 standby", &route, &row));
        assert!(matches_node(NodeFilter::All, NodeUsageFilter::Used, "192.0.2.9", &route, &row));
        assert!(!matches_node(NodeFilter::Relay, NodeUsageFilter::All, "", &route, &row));
        assert!(!matches_node(NodeFilter::All, NodeUsageFilter::All, "flip3 tls", &route, &row));
        assert!(matches_query("example refresh", || "https://Example.org/list Refresh due".into()));
    }

    #[test]
    fn usage_filter_separates_unused_standby_and_active_nodes() {
        let route = Route::Relay("https://relay.example/".parse().unwrap());
        let unused = routes::Row::default();
        let standby = routes::Row {
            peers: vec![routes::Use {
                device: "Laptop".into(),
                allocation: None,
                protocol: "Shared connection",
                selected: false,
                rtt: Some(32),
            }],
            ..Default::default()
        };
        let active = routes::Row {
            peers: vec![routes::Use {
                device: "Laptop".into(),
                allocation: None,
                protocol: "Shared connection",
                selected: true,
                rtt: Some(12),
            }],
            ..Default::default()
        };

        assert!(matches_node(NodeFilter::All, NodeUsageFilter::All, "", &route, &unused));
        assert!(!matches_node(NodeFilter::All, NodeUsageFilter::Used, "", &route, &unused));
        assert!(!matches_node(NodeFilter::All, NodeUsageFilter::InUse, "", &route, &unused));

        assert!(matches_node(NodeFilter::All, NodeUsageFilter::Used, "", &route, &standby));
        assert!(!matches_node(NodeFilter::All, NodeUsageFilter::InUse, "", &route, &standby));

        assert!(matches_node(NodeFilter::All, NodeUsageFilter::Used, "", &route, &active));
        assert!(matches_node(NodeFilter::All, NodeUsageFilter::InUse, "", &route, &active));
    }
}
