use super::{Controls, NetworkAction, NetworkOverview, NetworkPage, time};
use crate::{
    components::{ButtonVariant, Icon},
    connections::{
        latency_label,
        route::{Route, copy_address},
    },
    network::NetworkPeer,
    theme::{TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
use paxri_core::{
    connection::PeerConnection,
    network_log::{ConnectionKey, EventKind},
};

impl NetworkPage {
    pub(super) fn connections(
        &self,
        data: &NetworkOverview<'_>,
        notice: Option<&str>,
        controls: &Controls,
    ) -> Div {
        let ui = controls.ui;
        let peers = data.peers.as_deref().unwrap_or_default();
        let connected = peers
            .iter()
            .filter(|peer| !peer.connections.is_empty())
            .count();
        let mut body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .px(controls.inset())
            .py_4();
        let title = if connected > 0 {
            format!("Connected devices ({connected})")
        } else {
            "Connections".into()
        };
        body = body.child(div().text_role(TextRole::Subtitle).child(title));
        if connected == 0 {
            let text = if data.peers.is_none() {
                "Live connection data unavailable."
            } else if peers.is_empty() {
                "No paired devices."
            } else {
                "No active connections."
            };
            body = body.child(ui.muted(text).py_3());
        }
        for peer in peers.iter().filter(|p| !p.connections.is_empty()) {
            let mut group = div()
                .w_full()
                .min_w_0()
                .flex_none()
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(rgb(ui.colors.border));
            for (index, conn) in peer.connections.iter().enumerate() {
                group = group.child(self.connection_row(peer, conn, index, notice, controls));
            }
            body = body.child(self.reveal_row(peer.key, group));
        }
        for peer in peers.iter().filter(|p| p.connections.is_empty()) {
            body = body.child(self.reveal_row(
                peer.key,
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_3()
                    .border_b_1()
                    .border_color(rgb(ui.colors.border))
                    .child(ui.device_icon(peer.platform))
                    .child(ui.muted(peer.name.to_owned()).flex_1().min_w_0().truncate())
                    .child(ui.caption("Disconnected")),
            ));
        }
        if data.peers.is_some() || data.relays.is_some() || data.directory.is_some() {
            let on_click = controls.action.clone();
            let inventory = div()
                .id("network-inventory")
                .role(Role::Button)
                .aria_expanded(self.inventory)
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_2()
                .min_h(px(40.))
                .border_1()
                .border_color(transparent_black())
                .focus_visible(|s| s.border_color(rgb(ui.colors.ring)))
                .on_click(move |_, w, cx| on_click(NetworkAction::Inventory, w, cx))
                .child(
                    if self.inventory {
                        Icon::ChevronDown
                    } else {
                        Icon::ChevronRight
                    }
                    .draw(14.),
                )
                .child("Nodes and directories");
            body = body.child(div().mt_3().child(inventory));
            if self.inventory {
                let refresh = data
                    .directory
                    .filter(|d| !d.sources.is_empty())
                    .map(|directory| {
                        controls
                            .button(
                                "network-refresh",
                                "Refresh directories",
                                ButtonVariant::Ghost,
                                NetworkAction::Refresh,
                            )
                            .disabled(directory.sources.iter().any(|s| s.fetching))
                    });
                body = body.child(data.inventory(ui, refresh));
            }
        }
        body
    }

    fn reveal_row(&self, peer: &str, row: Div) -> Stateful<Div> {
        let id = SharedString::from(format!("network-peer-{peer}"));
        if self.expanded_peer() != Some(peer) || !self.reveal_peer.replace(false) {
            return row.id(id);
        }
        // Resolve the row against the mounted viewport, including on the first visit.
        let anchor = ScrollAnchor::for_handle(self.connections_scroll.clone());
        let target = anchor.clone();
        row.on_children_prepainted(move |_, window, cx| {
            target.scroll_to(window, cx);
            window.request_animation_frame();
        })
        .id(id)
        .anchor_scroll(Some(anchor))
    }

    fn connection_row(
        &self,
        peer: &NetworkPeer<'_>,
        conn: &PeerConnection,
        index: usize,
        notice: Option<&str>,
        controls: &Controls,
    ) -> Div {
        let id = format!(
            "{}-{}-{:?}-{:?}",
            peer.key,
            conn.protocol,
            conn.connection_id,
            conn.traffic.map(|t| t.connected_at_ms)
        );
        let (route, address) = Route::selected(conn);
        let ui = controls.ui;
        let open = self.expanded.as_ref().is_some_and(|e| {
            e.peer == peer.key && e.link.as_ref().map_or(index == 0, |link| link == &id)
        });
        let more = controls.action.clone();
        let expand = if open {
            NetworkAction::Collapse
        } else {
            NetworkAction::Expand {
                peer: peer.key.to_owned(),
                link: id.clone(),
            }
        };
        let title = if index == 0 {
            peer.name
        } else {
            conn.protocol.as_str()
        };
        let route_name = route.summary();
        let label = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_role(TextRole::Subtitle)
                    .truncate()
                    .child(title.to_owned()),
            )
            .child(ui.caption(route_name.clone()));
        let rtt = div()
            .flex_none()
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .child(
                div()
                    .text_role(TextRole::Body)
                    .child(latency_label(conn.rtt_ms)),
            )
            .child(ui.caption("Peer RTT"));
        let summary = div()
            .id(SharedString::from(id.clone()))
            .role(Role::Button)
            .aria_expanded(open)
            .aria_label(format!("{}: {}, {}", peer.name, conn.protocol, route_name))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(if controls.compact { 8. } else { 12. }))
            .py(px(14.))
            .hover(|s| s.bg(rgb(ui.colors.accent.background)))
            .focus_visible(|s| s.bg(rgb(ui.colors.accent.background)))
            .on_click(move |_, w, cx| more(expand.clone(), w, cx))
            .child(if index == 0 {
                ui.device_icon(peer.platform)
            } else {
                div().w(px(34.)).flex_none()
            })
            .child(label)
            .child(rtt)
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(ui.colors.muted_foreground))
                    .child(
                        if open {
                            Icon::ChevronDown
                        } else {
                            Icon::ChevronRight
                        }
                        .draw(16.),
                    ),
            );
        let row = div().w_full().min_w_0().flex().flex_col().child(summary);
        if !open {
            return row;
        }

        let mut detail = div()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_1()
            .ml(px(if controls.compact { 10. } else { 46. }))
            .pl_3()
            .mb(px(14.))
            .border_l_2()
            .border_color(rgb(ui.colors.border));
        let activity = conn
            .stream_labels_matching(|_| true)
            .collect::<Vec<_>>()
            .join(", ");
        detail = detail.child(
            div()
                .text_role(TextRole::Body)
                .child(if activity.is_empty() {
                    conn.protocol.clone()
                } else {
                    format!("{}  —  {activity}", conn.protocol)
                }),
        );
        let mut standby: Vec<_> = conn.path_candidates.iter().filter(|p| !p.selected).collect();
        standby.sort_by_key(|p| p.rtt_ms);
        for path in standby {
            detail = detail.child(ui.caption(format!(
                "Standby  {}  ·  Peer RTT  {}",
                Route::from_path(path.kind, &path.address, Some(path)).summary(),
                latency_label(Some(path.rtt_ms))
            )));
        }
        let mut fields = route.fields();
        if let Some(addr) = route.remote_allocation(address) {
            fields.push(("Remote TURN allocation".into(), addr.into()));
        }
        for (i, (label, value)) in fields.into_iter().enumerate() {
            let copy = copy_address(
                ui,
                SharedString::from(format!("net-copy-{id}-{i}")),
                &label,
                value.clone(),
            );
            let copy = if controls.compact {
                copy
            } else {
                copy.max_height(px(22.))
            };
            detail = detail.child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        ui.caption(format!("{label}  {value}"))
                            .min_w_0()
                            .flex_initial(),
                    )
                    .child(copy),
            );
        }
        if let (Some(cid), Some(traffic)) = (conn.connection_id, conn.traffic) {
            let scope = ConnectionKey {
                peer: peer.key.into(),
                id: cid,
                opened_ms: traffic.connected_at_ms,
            };
            detail = detail.child(
                ui.caption("Recent route selections")
                    .mt_2()
                    .font_weight(FontWeight::SEMIBOLD),
            );
            let mut recent = self
                .entries
                .iter()
                .rev()
                .filter(|r| r.connection.as_ref() == Some(&scope) && r.kind == EventKind::Route)
                .take(3)
                .peekable();
            if recent.peek().is_none() {
                detail = detail.child(
                    ui.caption(notice.unwrap_or("No recorded route selections.").to_owned()),
                );
            }
            for event in recent {
                detail = detail.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .when(controls.compact, |row| row.flex_col())
                        .when(!controls.compact, |row| row.flex_wrap())
                        .gap_x_2()
                        .child(
                            ui.caption(time(event.time_ms))
                                .font(controls.mono.clone())
                                .flex_none(),
                        )
                        .child(ui.caption(event.message.clone()).min_w_0().max_w_full()),
                );
            }
            detail = detail.child(div().mt_2().flex().child(controls.button(
                format!("net-show-{id}"),
                "View connection logs",
                ButtonVariant::Outline,
                NetworkAction::Logs(scope),
            )));
        }
        row.child(detail)
    }
}
