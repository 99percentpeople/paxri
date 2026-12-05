use super::{NetworkOverview, NodeFilter, directory_state, matches_query, page::NodeFilters, routes};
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
    pub(super) fn inventory(&self, ui: Ui, mut refresh: Option<Button>, nodes: routes::Nodes<'_>,
        filters: &NodeFilters, query: &str) -> (Div, usize, usize) {
        let mut list = div().w_full().min_w_0().flex().flex_col();
        let mut matches = 0;
        let total = nodes.total + self.directory.map_or(0, |d| d.sources.len());
        if filters.kind != NodeFilter::Directories {
            for (route, row) in nodes.rows {
                if !matches_node(filters.kind, query, &route, &row) { continue; }
                matches += 1;
                list = list.child(node_entry(ui, route, row));
            }
        }
        if filters.device.is_none() && matches!(filters.kind, NodeFilter::All | NodeFilter::Directories)
            && let Some(directory) = self.directory
        {
            let now = unix_time_ms();
            let mut heading = true;
            for source in &directory.sources {
                let state = directory_state(source, now);
                if !matches_query(query, || format!("directory {} {state}", source.url)) { continue; }
                matches += 1;
                if heading {
                    list = list.child(div().mt_3().flex().flex_wrap().items_center().justify_between()
                        .child(div().text_role(TextRole::Subtitle).child("Node directories"))
                        .children(refresh.take()));
                    heading = false;
                }
                let url = &source.url;
                let location = &url[url::Position::BeforeHost..url::Position::AfterPath];
                let title = location.trim_end_matches('/');
                let header = label(
                    title,
                    ui.caption(state)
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
        }
        if matches == 0 {
            let message = if self.peers.is_none() && self.directory.is_none() && self.relays.is_none()
                && self.turn_probes.is_none() && self.configured_turn.is_none() {
                "Live node data unavailable."
            } else if !query.is_empty() || filters.kind != NodeFilter::All || filters.device.is_some() {
                "No matching nodes or directories."
            } else {
                "No nodes or directories."
            };
            list = list.child(ui.caption(message).py_2());
        }
        (list, matches, total)
    }
}

fn matches_node(filter: NodeFilter, query: &str, route: &Route, row: &routes::Row<'_>) -> bool {
    let kind = match route {
        Route::Direct(..) | Route::Other(PathKind::Direct, _) => NodeFilter::Direct,
        Route::Relay(_) | Route::Other(PathKind::Relay, _) => NodeFilter::Relay,
        Route::Turn(_) | Route::Other(PathKind::Turn, _) => NodeFilter::Turn,
        Route::Other(..) => NodeFilter::All,
    };
    (filter == NodeFilter::All || filter == kind) && matches_query(query, || {
        let mut fields = vec![route.summary()];
        fields.extend(route.fields().into_iter().map(|(_, value)| value));
        if let Some(probe) = &row.probe { fields.push(probe.state.to_owned()); }
        for path in &row.peers {
            let state = if matches!(route, Route::Other(PathKind::Selecting, _)) { "Pending" }
                else if path.selected { "In use" } else { "Standby" };
            fields.push(format!("{} {} {state} {}", path.device, path.protocol, path.allocation.unwrap_or_default()));
        }
        fields.join(" ")
    })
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
    let metric = row.latency(&route).map(|(label, ms)| {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .items_end()
            .child(div().text_role(TextRole::Label).child(latency_label(ms)))
            .child(ui.caption(label))
    });
    if let Some(probe) = row.probe {
        meta = meta.child(ui.caption(probe.state));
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

#[cfg(test)]
mod tests {
    use super::{NodeFilter, Route, matches_node, matches_query, routes};

    #[test]
    fn type_and_search_terms_match_the_same_row() {
        let row = routes::Row { peers: vec![routes::Use {
            device: "Z Flip3".into(), allocation: Some("192.0.2.9:4500"),
            protocol: "Shared connection", selected: false, rtt: Some(40),
        }], ..Default::default() };
        let route = Route::Turn("turn:Example.org:3478?transport=udp".parse().unwrap());
        assert!(matches_node(NodeFilter::Turn, "flip3 udp 3478 standby", &route, &row));
        assert!(matches_node(NodeFilter::All, "192.0.2.9", &route, &row));
        assert!(!matches_node(NodeFilter::Relay, "", &route, &row));
        assert!(!matches_node(NodeFilter::All, "flip3 tls", &route, &row));
        assert!(matches_query("example refresh", || "https://Example.org/list Refresh due".into()));
    }
}
