//! Join the local node probes and the paths reported by each paired connection.
use super::{NetworkOverview, NodeLabel};
use paxri_config::{Url, nodes::NodeList};
use paxri_core::connection::{ConnectionPath, EgressRoute, EgressRtts, PathKind, PeerConnection};
use std::{collections::BTreeMap, net::IpAddr};

pub struct NetworkPeer<'a> {
    pub name: &'a str,
    pub key: &'a str,
    pub connections: &'a [PeerConnection],
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Route {
    Direct(String, Option<EgressRoute>, Option<IpAddr>),
    Relay(Url),
    Turn(Url),
    Other(PathKind, String),
}

impl Route {
    fn from_path(kind: PathKind, address: &str, details: Option<&ConnectionPath>) -> Self {
        match kind {
            PathKind::Direct => Self::Direct(
                address.to_owned(),
                details.and_then(|p| p.direct_route),
                details.and_then(|p| p.local_ip),
            ),
            PathKind::Relay => address
                .parse()
                .map(|u| Self::Relay(NodeList::Relays.key(&u)))
                .unwrap_or_else(|_| Self::Other(kind, address.to_owned())),
            PathKind::Turn if let Some(url) = details.and_then(|p| p.turn_url.as_ref()) => {
                Self::Turn(NodeList::Turn.key(url))
            }
            _ => Self::Other(kind, address.to_owned()),
        }
    }

    pub(super) fn labels(&self) -> (String, String) {
        match self {
            Self::Direct(address, route, local) => {
                let kind = match route {
                    Some(EgressRoute::Bypass) => "Direct UDP · Bypass",
                    Some(EgressRoute::System) => "Direct UDP · System",
                    None => "Direct",
                };
                (
                    address.clone(),
                    local.map_or_else(|| kind.to_owned(), |ip| format!("{kind} · from {ip}")),
                )
            }
            Self::Relay(url) => (NodeLabel::new(url).title, "Relay".into()),
            Self::Turn(url) => {
                let label = NodeLabel::new(url);
                (
                    label.title,
                    format!("TURN · {}", label.transport.unwrap_or("TURN")),
                )
            }
            Self::Other(kind, address) if address.is_empty() => {
                (kind.label().into(), String::new())
            }
            Self::Other(kind, address) => (address.clone(), kind.label().into()),
        }
    }
}

pub(super) struct Probe {
    pub state: &'static str,
    pub rtt: Option<u64>,
    pub routes: Option<EgressRtts>,
}

#[derive(Default)]
pub(super) struct Row<'a> {
    pub probe: Option<Probe>,
    pub peers: Vec<Use<'a>>,
}

pub(super) struct Use<'a> {
    pub device: String,
    pub protocol: &'a str,
    pub selected: bool,
    pub rtt: Option<u64>,
}

pub(super) fn collect<'a>(overview: &NetworkOverview<'a>) -> Vec<(Route, Row<'a>)> {
    let mut rows = BTreeMap::<Route, Row>::new();
    for node in overview.relays.unwrap_or_default() {
        let probe = Probe {
            state: super::relay_state(node),
            rtt: node.rtt_ms,
            routes: node.routes,
        };
        rows.entry(Route::Relay(NodeList::Relays.key(&node.url)))
            .or_default()
            .probe = Some(probe);
    }
    let configured = overview
        .configured_turn
        .or_else(|| overview.directory.map(|d| d.turn.as_slice()))
        .unwrap_or_default();
    for url in configured
        .iter()
        .chain(overview.turn_probes.into_iter().flat_map(|p| p.keys()))
    {
        let key = NodeList::Turn.key(url);
        let sample = overview.turn_probes.and_then(|p| p.get(&key));
        let state = match sample {
            Some(s) if s.rtt_ms.is_some() => "Reachable",
            Some(s) if s.checked_at_ms.is_some() => "No reply",
            _ if overview.turn_enabled == Some(false) => "Disabled",
            _ if overview.turn_probes.is_none() => "Probe unavailable",
            _ => "Awaiting probe",
        };
        rows.entry(Route::Turn(key)).or_default().probe = Some(Probe {
            state,
            rtt: sample.and_then(|s| s.rtt_ms),
            routes: sample.and_then(|s| s.routes),
        });
    }

    let peers = overview.peers.as_deref().unwrap_or_default();
    let mut names = BTreeMap::new();
    for peer in peers {
        *names.entry(peer.name).or_insert(0) += 1;
    }
    for peer in peers {
        let device = if names[peer.name] > 1 && peer.key != peer.name {
            let key = if peer.key.len() == 64 && peer.key.bytes().all(|b| b.is_ascii_hexdigit()) {
                &peer.key[..12]
            } else {
                peer.key
            };
            format!("{} ({key})", peer.name)
        } else {
            peer.name.to_owned()
        };
        for conn in peer.connections {
            let mut add = |route: Route, selected, rtt| {
                rows.entry(route).or_default().peers.push(Use {
                    device: device.clone(),
                    protocol: &conn.protocol,
                    selected,
                    rtt,
                });
            };
            for path in &conn.path_candidates {
                add(
                    Route::from_path(path.kind, &path.address, Some(path)),
                    path.selected,
                    Some(path.rtt_ms),
                );
            }
            // Older gateways only report the selected path. A new connection may
            // already have candidates while QUIC is still selecting its route.
            if conn.path_candidates.is_empty() || conn.path == PathKind::Selecting {
                add(
                    Route::from_path(conn.path, conn.address.as_deref().unwrap_or(""), None),
                    conn.path != PathKind::Selecting,
                    conn.rtt_ms,
                );
            }
        }
    }

    let mut rows: Vec<_> = rows.into_iter().collect();
    for (_, row) in &mut rows {
        row.peers.sort_by(|a, b| {
            (!a.selected, &a.device, a.protocol).cmp(&(!b.selected, &b.device, b.protocol))
        });
    }
    // Stable order while latency readings change.
    rows.sort_by_key(|(_, row)| {
        if row.peers.iter().any(|p| p.selected) {
            0
        } else if row.peers.is_empty() {
            2
        } else {
            1
        }
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use paxri_core::connection::RelayNodeStatus;
    use serde_json::json;

    fn connection(protocol: &str, path: &str, address: &str) -> PeerConnection {
        serde_json::from_value(
            json!({ "protocol": protocol, "path": path, "address": address, "rtt_ms": 72 }),
        )
        .unwrap()
    }

    #[test]
    fn devices_follow_their_selected_path_and_native_relay_probes_join_by_canonical_url() {
        let relay = "https://shared.example./";
        let direct = "192.0.2.7:9000";
        let mut shared = connection("Shared connection", "direct", direct);
        shared.path_candidates = serde_json::from_value(json!([
            {"kind":"direct","address":direct,"selected":true,"rtt_ms":8,"direct_route":"system"},
            {"kind":"relay","address":relay,"selected":false,"rtt_ms":72}
        ]))
        .unwrap();
        let mut laptop = [
            shared,
            connection("File transfer connection", "relay", relay),
        ];
        let other = [connection("Shared connection", "relay", relay)];
        let node = [RelayNodeStatus {
            url: "https://shared.example/".parse().unwrap(),
            rtt_ms: Some(3),
            checked_at_ms: Some(1),
            connected: true,
            routes: None,
        }];
        for direct_selected in [true, false] {
            laptop[0].path_candidates[0].selected = direct_selected;
            laptop[0].path_candidates[1].selected = !direct_selected;
            let rows = collect(&NetworkOverview {
                peers: Some(vec![
                    NetworkPeer {
                        name: "Desk",
                        key: "work",
                        connections: &laptop,
                    },
                    NetworkPeer {
                        name: "Desk",
                        key: "home",
                        connections: &other,
                    },
                ]),
                relays: Some(&node),
                ..Default::default()
            });
            assert_eq!(rows.len(), 2);
            assert!(rows[0].1.peers.iter().any(|p| p.selected));
            let (key, direct_row) = rows
                .iter()
                .find(|(k, _)| matches!(k, Route::Direct(..)))
                .unwrap();
            assert!(key.labels().1.contains("System"));
            assert_eq!(direct_row.peers[0].selected, direct_selected);
            let (_, relay_row) = rows
                .iter()
                .find(|(k, _)| matches!(k, Route::Relay(_)))
                .unwrap();
            assert_eq!(relay_row.probe.as_ref().unwrap().rtt, Some(3));
            assert_eq!(relay_row.peers.len(), 3);
            assert!(
                relay_row
                    .peers
                    .iter()
                    .any(|p| p.device == "Desk (home)" && p.selected && p.rtt == Some(72))
            );
            assert!(relay_row.peers.iter().any(|p| p.device == "Desk (work)"
                && p.protocol == "File transfer connection"
                && p.selected));
            assert_eq!(
                relay_row.peers.iter().filter(|p| p.selected).count(),
                if direct_selected { 2 } else { 3 }
            );
        }
    }

    #[test]
    fn turn_usage_attaches_only_to_the_allocated_carrier_and_legacy_allocations_stay_visible() {
        let urls = ["turn:example.org:443", "turns:example.org:443"]
            .map(|s| NodeList::Turn.parse(s).unwrap());
        let mut tls = connection("Shared connection", "turn", "192.0.2.9:41903");
        tls.path_candidates =
            serde_json::from_value(json!([{"kind":"turn","address":"192.0.2.9:41903",
            "selected":true,"rtt_ms":25,"turn_url": urls[1] }]))
            .unwrap();
        let paths = [
            tls,
            connection("File transfer connection", "turn", "192.0.2.9:41904"),
        ];
        let rows = collect(&NetworkOverview {
            peers: Some(vec![NetworkPeer {
                name: "Phone",
                key: "phone",
                connections: &paths,
            }]),
            configured_turn: Some(&urls),
            ..Default::default()
        });
        assert_eq!(rows.len(), 3);
        let r = |target| &rows.iter().find(|(k, _)| *k == target).unwrap().1;
        assert!(r(Route::Turn(urls[0].clone())).peers.is_empty());
        assert_eq!(r(Route::Turn(urls[1].clone())).peers[0].rtt, Some(25));
        assert_eq!(
            r(Route::Other(PathKind::Turn, "192.0.2.9:41904".into())).peers[0].protocol,
            "File transfer connection"
        );
    }
}
