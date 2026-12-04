//! Read-only observations at the end of the Network settings page.
use super::{SettingsGroup, catalog, relays::NodeLabel};
use crate::components::{Ui, tooltip};
use crate::connections::latency_label;
use crate::theme::{SPACE_1, SPACE_2, SPACE_3, TextRole, TypographyExt};
use gpui::{prelude::*, *};
use paxri_config::{
    Url,
    nodes::{DirectoryStatus, NodeList, SourceStatus},
};
use paxri_core::connection::{
    EgressRoute, EgressRtts, PathKind, PeerConnection, RelayNodeStatus, TurnProbe, TurnProbes, unix_time_ms,
};
use std::collections::BTreeMap;

#[derive(Default)]
pub struct NetworkOverview<'a> {
    /// None means the gateway has not supplied a snapshot. An empty snapshot is idle.
    pub peers: Option<Vec<(&'a str, &'a [PeerConnection])>>,
    pub relays: Option<&'a [RelayNodeStatus]>,
    pub directory: Option<&'a DirectoryStatus>,
    pub configured_turn: Option<&'a [Url]>,
    pub turn_enabled: Option<bool>,
    pub turn_probes: Option<&'a TurnProbes>,
}

impl NetworkOverview<'_> {
    pub fn group(self, ui: Ui) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::NETWORK_OVERVIEW);
        group
            .add(
                "",
                "Current connections",
                "",
                "peer device path direct relay TURN latency RTT",
                ui.caption("End-to-end RTT"),
            )
            .details = Some(peer_rows(ui, self.peers).into_any_element());

        if let Some(nodes) = self.relays {
            let mut rows = list();
            for (i, node) in nodes.iter().enumerate() {
                let state = ui
                    .caption(relay_state(node))
                    .when(node.connected, |d| d.text_color(rgb(ui.colors.success)));
                let label = named(NodeLabel::new(&node.url).title, state);
                rows = rows.child(
                    report_row(label, route_measurement(ui, node.routes, measurement(node.rtt_ms)))
                        .id(("overview-relay", i))
                        .tooltip(tooltip(node.url.to_string().into())),
                );
            }
            if nodes.is_empty() {
                rows = rows.child(ui.muted("No relay nodes to probe."));
            }
            group
                .add(
                    "",
                    "Relay probes",
                    "",
                    "node gateway home relay reachability latency RTT",
                    ui.caption("Gateway → relay RTT"),
                )
                .details = Some(rows.into_any_element());
        }

        if let Some(urls) = self
            .configured_turn
            .or_else(|| self.directory.map(|d| d.turn.as_slice()))
        {
            let mut rows = list();
            for (address, transports) in turn_hosts(urls) {
                let values =
                    div()
                        .flex()
                        .flex_col()
                        .gap(SPACE_1)
                        .children(transports.into_iter().map(|(mode, url)| {
                            let sample = self.turn_probes.and_then(|probes| probes.get(&url));
                            let rtt = match sample {
                                Some(TurnProbe {
                                    rtt_ms: Some(ms), ..
                                }) => measurement(Some(*ms)),
                                Some(TurnProbe {
                                    checked_at_ms: Some(_),
                                    ..
                                }) => ui.caption("No reply"),
                                Some(_) => ui.caption("Pending"),
                                None => ui.caption("—"),
                            };
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(SPACE_2)
                                .child(ui.caption(mode))
                                .child(route_measurement(ui, sample.and_then(|s| s.routes), rtt).min_w(px(64.)).text_right())
                        }));
                rows = rows.child(report_row(name(address), values));
            }
            if urls.is_empty() {
                rows = rows.child(ui.muted("No TURN servers selected."));
            }
            let description = if self.turn_enabled == Some(false) {
                "TURN is disabled in settings."
            } else if self.turn_probes.is_none() {
                "Update the gateway to see TURN probe results."
            } else {
                "Local probes use the transport shown for each server."
            };
            group
                .add(
                    "",
                    "TURN candidates",
                    description,
                    "server address port transport UDP TCP TLS probe latency RTT",
                    ui.caption("Gateway → TURN RTT"),
                )
                .details = Some(rows.into_any_element());
        }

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

fn peer_rows(ui: Ui, peers: Option<Vec<(&str, &[PeerConnection])>>) -> Div {
    let Some(mut peers) = peers else {
        return list().child(ui.muted("Live connection data is unavailable."));
    };
    peers.retain(|(_, paths)| !paths.is_empty());
    if peers.is_empty() {
        return list().child(ui.muted("No active peer connections."));
    }
    // Keep device rows still when RTTs change. Each gateway reports the shared path first.
    peers.sort_by(|(a, _), (b, _)| a.cmp(b));
    let mut rows = list();
    for (i, (peer, paths)) in peers.into_iter().enumerate() {
        let mut device = list().id(("overview-peer", i));
        for (j, path) in paths.iter().enumerate() {
            let label = named(
                peer.to_owned(),
                ui.caption(path_detail(path, paths.len() > 1)),
            );
            device = device.child(
                report_row(label, measurement(path.rtt_ms))
                    .id(("overview-path", j))
                    .when_some(path.address.as_ref(), |row, address| {
                        row.tooltip(tooltip(address.clone().into()))
                    }),
            );
        }
        rows = rows.child(device);
    }
    rows
}

fn path_detail(path: &PeerConnection, show_protocol: bool) -> String {
    let mut label = path.path.label().to_owned();
    if path.path == PathKind::Relay
        && let Some(url) = path.address.as_deref().and_then(|s| s.parse::<Url>().ok())
    {
        label = format!("{label} · {}", NodeLabel::new(&url).title);
    }
    if show_protocol && !path.protocol.is_empty() {
        label = format!("{} · {label}", path.protocol);
    }
    label
}

fn relay_state(node: &RelayNodeStatus) -> &'static str {
    match (node.connected, node.rtt_ms, node.checked_at_ms) {
        (true, _, _) => "Connected",
        (false, Some(_), _) => "Reachable",
        (false, None, Some(_)) => "Unreachable",
        (false, None, None) => "Awaiting probe",
    }
}

fn turn_hosts(urls: &[Url]) -> BTreeMap<String, Vec<(&'static str, Url)>> {
    let mut hosts = BTreeMap::<_, Vec<_>>::new();
    for url in urls {
        let label = NodeLabel::new(url);
        if let Some(transport) = label.transport {
            let transports = hosts.entry(label.title).or_default();
            if !transports.iter().any(|(mode, _)| *mode == transport) {
                transports.push((transport, NodeList::Turn.key(url)));
            }
        }
    }
    hosts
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
        ui.caption(text).when(selected, |d| d.text_color(rgb(ui.colors.success)))
    };
    div().flex().flex_col().items_end()
        .child(row("System", rtts.system_ms, EgressRoute::System))
        .child(row("Bypass", rtts.bypass_ms, EgressRoute::Bypass))
}

fn measurement(rtt_ms: Option<u64>) -> Div {
    div()
        .text_role(TextRole::Subtitle)
        .child(latency_label(rtt_ms))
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
    use super::{
        PathKind, PeerConnection, RelayNodeStatus, latency_label, path_detail, relay_state,
        turn_hosts,
    };
    use paxri_config::nodes::NodeList;
    use std::collections::BTreeMap;

    #[test]
    fn group_turn_transports_only_at_the_same_host_and_port() {
        let urls = [
            "turn:examPle.org:443",
            "turns:example.org:443",
            "turn:example.org:3478",
            "turn:example.org:443?transport=udp",
            "turn:[2001:db8::1]:443?transport=tcp",
        ]
        .map(|s| NodeList::Turn.parse(s).unwrap());
        let hosts = turn_hosts(&urls);
        assert_eq!(hosts.len(), 3);
        assert_eq!(
            hosts["example.org:443"],
            [("UDP", urls[0].clone()), ("TLS", urls[1].clone())]
        );
        assert_eq!(hosts["example.org:3478"], [("UDP", urls[2].clone())]);
        assert_eq!(hosts["[2001:db8::1]:443"], [("TCP", urls[4].clone())]);
    }

    #[test]
    fn describe_each_physical_path_without_identifying_a_turn_server_from_its_allocation() {
        let mut path = PeerConnection {
            protocol: "File transfer connection".into(),
            connection_id: None,
            streams: BTreeMap::new(),
            path: PathKind::Relay,
            address: Some("https://aps1-1.relay.n0.iroh.link./".into()),
            rtt_ms: Some(51),
            traffic: None,
        };
        assert_eq!(path_detail(&path, false), "Relay · Asia Pacific");
        assert_eq!(
            path_detail(&path, true),
            "File transfer connection · Relay · Asia Pacific"
        );
        path.path = PathKind::Turn;
        path.address = Some("192.0.2.7:59321".into());
        assert_eq!(path_detail(&path, false), "TURN relay");
        path.path = PathKind::Selecting;
        path.rtt_ms = None;
        assert_eq!(path_detail(&path, false), "Selecting path");
        assert_eq!(latency_label(path.rtt_ms), "—");
        assert_eq!(latency_label(Some(0)), "<1 ms");
    }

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
        assert_eq!(relay_state(&node), "Connected");
        assert_eq!(latency_label(node.rtt_ms), "—");
    }
}
