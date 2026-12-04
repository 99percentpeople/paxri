//! Read-only observations at the end of the Network settings page.
mod routes;
use super::{SettingsGroup, catalog};
use crate::components::{Ui, tooltip};
use crate::connections::{latency_label, route::{Route, RouteDetails}};
use crate::theme::{SPACE_1, SPACE_2, SPACE_3, TextRole, TypographyExt};
use gpui::{prelude::*, *};
use paxri_config::{
    Url,
    nodes::{DirectoryStatus, SourceStatus},
};
use paxri_core::connection::{
    EgressRoute, EgressRtts, PathKind, RelayNodeStatus, TurnProbes, unix_time_ms,
};
pub use routes::NetworkPeer;

#[derive(Default)]
pub struct NetworkOverview<'a> {
    /// None means the gateway has not supplied a snapshot. An empty snapshot is idle.
    pub peers: Option<Vec<NetworkPeer<'a>>>,
    pub relays: Option<&'a [RelayNodeStatus]>,
    pub directory: Option<&'a DirectoryStatus>,
    pub configured_turn: Option<&'a [Url]>,
    pub turn_enabled: Option<bool>,
    pub turn_probes: Option<&'a TurnProbes>,
}

impl NetworkOverview<'_> {
    pub fn group(self, ui: Ui) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::NETWORK_OVERVIEW);
        let mut lines = list();
        match self.peers.as_deref() {
            None => lines = lines.child(ui.muted("Live connection data is unavailable.")),
            Some(peers) if peers.iter().all(|p| p.connections.is_empty()) => {
                lines = lines.child(ui.muted("No active peer connections."));
            }
            _ => {}
        }
        for (i, (route, row)) in routes::collect(&self).into_iter().enumerate() {
            let mut fields = route.fields();
            let mut block = list().py(SPACE_2);
            if i > 0 {
                block = block.border_t_1().border_color(rgb(ui.colors.border));
            }
            let heading = route.heading(ui);
            let header = if let Some(probe) = row.probe {
                let label = div()
                    .min_w_0()
                    .child(heading)
                    .child(ui.caption(probe.state));
                report_row(
                    label,
                    route_measurement(
                        ui,
                        probe.routes,
                        ui.caption(format!("Node RTT  {}", latency_label(probe.rtt))),
                    ),
                )
            } else {
                heading
            };
            for path in &row.peers {
                if let Some(allocation) = path.allocation {
                    let label = format!("Remote TURN allocation for {} ({})", path.device, path.protocol);
                    fields.push((label, allocation.to_owned()));
                }
            }
            block = block.child(RouteDetails {
                id: format!("network-route-{route:?}").into(),
                header,
                fields,
            });
            let pending = matches!(route, Route::Other(PathKind::Selecting, _));
            for path in row.peers {
                let state = if pending {
                    "Pending"
                } else if path.selected {
                    "In use"
                } else {
                    "Standby"
                };
                let device = named(
                    path.device,
                    ui.caption(state)
                        .when(path.selected, |d| d.text_color(rgb(ui.colors.success))),
                );
                let label = div()
                    .min_w_0()
                    .child(device)
                    .when(!path.protocol.is_empty(), |d| {
                        d.child(ui.caption(path.protocol))
                    });
                let value = if pending {
                    div()
                } else {
                    ui.caption(format!("Peer RTT  {}", latency_label(path.rtt)))
                };
                block = block.child(report_row(label, value).pl(SPACE_3));
            }
            lines = lines.child(block);
        }
        group.add("", "Connection routes", "Node RTT is measured from this gateway. Peer RTT is end to end.",
            "paired device current connection direct UDP relay TURN carrier node gateway peer latency RTT standby bypass",
            Empty).details = Some(lines.into_any_element());

        if let Some(directory) = self.directory {
            let mut rows = list();
            let now = unix_time_ms();
            for (i, source) in directory.sources.iter().enumerate() {
                let url = source.url.as_str();
                rows = rows.child(
                    div()
                        .id(("overview-directory", i))
                        .min_w_0()
                        .child(name(url.trim_end_matches('/').to_owned()).text_ellipsis_middle())
                        .child(ui.caption(directory_state(source, now)))
                        .tooltip(tooltip(url.to_owned().into())),
                );
            }
            if directory.sources.is_empty() {
                rows = rows.child(ui.muted("No active node directories."));
            }
            group
                .add(
                    "",
                    "Directory status",
                    "",
                    "source expiry refresh error",
                    Empty,
                )
                .details = Some(rows.into_any_element());
        }
        group
    }
}

fn relay_state(node: &RelayNodeStatus) -> &'static str {
    match (node.connected, node.rtt_ms, node.checked_at_ms) {
        (true, _, _) => "Gateway connected",
        (false, Some(_), _) => "Reachable",
        (false, None, Some(_)) => "Unreachable",
        (false, None, None) => "Awaiting probe",
    }
}

fn directory_state(source: &SourceStatus, now: i64) -> String {
    if source.fetching {
        "Refreshing…".into()
    } else if let Some(error) = &source.error {
        error.clone()
    } else {
        match source.expires_at_ms {
            Some(expires) if expires > now => {
                let minutes = (expires.saturating_sub(now) as u64).div_ceil(60_000);
                format!("Refresh in {minutes} min")
            }
            Some(_) => "Refresh due".into(),
            None => "Waiting for refresh".into(),
        }
    }
}

fn list() -> Div {
    div().w_full().min_w_0().flex().flex_col().gap(SPACE_1)
}

fn name(title: String) -> Div {
    div()
        .min_w_0()
        .max_w_full()
        .truncate()
        .text_role(TextRole::Label)
        .child(title)
}

fn named(title: String, detail: Div) -> Div {
    div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(SPACE_2)
        .child(name(title))
        .child(detail.min_w_0())
}

fn route_measurement(ui: Ui, routes: Option<EgressRtts>, fallback: Div) -> Div {
    let Some(rtts) = routes else { return fallback };
    let row = |label: &str, ms, route| {
        let selected = rtts.selected == Some(route);
        let mark = if selected { " ✓" } else { "" };
        let text = format!("{label}{mark}  {}", latency_label(ms));
        ui.caption(text)
            .when(selected, |d| d.text_color(rgb(ui.colors.success)))
    };
    div()
        .flex()
        .flex_col()
        .items_end()
        .child(ui.caption("Node RTT"))
        .child(row("System", rtts.system_ms, EgressRoute::System))
        .child(row("Bypass", rtts.bypass_ms, EgressRoute::Bypass))
}

fn report_row(label: Div, value: Div) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(SPACE_3)
        .py(SPACE_1)
        .child(label.flex_1())
        .child(value.flex_none().whitespace_nowrap().text_right())
}

#[cfg(test)]
mod tests {
    use super::{RelayNodeStatus, latency_label, relay_state};

    #[test]
    fn distinguish_a_pending_probe_a_failed_probe_and_a_connected_relay() {
        let mut node = RelayNodeStatus {
            routes: None,
            url: "https://relay.example/".parse().unwrap(),
            checked_at_ms: None,
            connected: false,
            rtt_ms: None,
        };
        assert_eq!(relay_state(&node), "Awaiting probe");
        node.checked_at_ms = Some(10);
        assert_eq!(relay_state(&node), "Unreachable");
        node.rtt_ms = Some(25);
        assert_eq!(relay_state(&node), "Reachable");
        node.connected = true;
        node.rtt_ms = None;
        assert_eq!(relay_state(&node), "Gateway connected");
        assert_eq!(latency_label(node.rtt_ms), "—");
    }
}
