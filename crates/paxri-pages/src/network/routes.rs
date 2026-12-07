//! Join the local node probes and the paths reported by each paired connection.
use super::NetworkOverview;
use crate::connections::route::Route;
use paxri_config::nodes::NodeList;
use paxri_core::connection::{EgressRtts, PathKind, PeerConnection};
use std::collections::BTreeMap;

pub struct NetworkPeer<'a> {
    pub platform: paxri_config::DevicePlatform,
    pub name: &'a str,
    pub key: &'a str,
    pub connections: &'a [PeerConnection],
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

impl Row<'_> {
    pub(super) fn latency(&self, route: &Route) -> Option<(&'static str, Option<u64>)> {
        if matches!(route, Route::Direct(..)) {
            // Several connections can share this address. Prefer a measured path in use.
            let best = self.peers.iter()
                .filter_map(|p| p.rtt.map(|ms| (!p.selected, ms)))
                .min();
            Some(("Peer RTT", best.map(|(_, ms)| ms)))
        } else {
            self.probe.as_ref().map(|probe| ("Node RTT", probe.rtt))
        }
    }
}

pub(super) struct Use<'a> {
    pub device: String,
    pub allocation: Option<&'a str>,
    pub protocol: &'a str,
    pub selected: bool,
    pub rtt: Option<u64>,
}

pub(super) struct Nodes<'a> {
    pub devices: BTreeMap<&'a str, String>,
    pub rows: Vec<(Route, Row<'a>)>,
    pub total: usize,
}

pub(super) fn device_names<'a>(peers: &[NetworkPeer<'a>]) -> BTreeMap<&'a str, String> {
    let mut names = BTreeMap::new();
    for peer in peers {
        *names.entry(peer.name).or_insert(0) += 1;
    }
    peers.iter().map(|peer| {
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
        (peer.key, device)
    }).collect()
}

pub(super) fn collect<'a>(overview: &NetworkOverview<'a>, device: Option<&str>) -> Nodes<'a> {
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
    let devices = device_names(peers);
    for peer in peers {
        for conn in peer.connections {
            let mut add = |route: Route, address, selected, rtt| {
                let allocation = route.remote_allocation(address);
                let row = rows.entry(route).or_default();
                if device.is_some_and(|id| id != peer.key) { return; }
                row.peers.push(Use {
                    device: devices[peer.key].clone(),
                    allocation,
                    protocol: &conn.protocol,
                    selected,
                    rtt,
                });
            };
            for path in &conn.path_candidates {
                add(
                    Route::from_path(path.kind, &path.address, Some(path)),
                    path.address.as_str(),
                    path.selected,
                    Some(path.rtt_ms),
                );
            }
            // Older gateways only report the selected path. A new connection may
            // already have candidates while QUIC is still selecting its route.
            if conn.path_candidates.is_empty() || conn.path == PathKind::Selecting {
                add(
                    Route::from_path(conn.path, conn.address.as_deref().unwrap_or(""), None),
                    conn.address.as_deref().unwrap_or_default(),
                    conn.path != PathKind::Selecting,
                    conn.rtt_ms,
                );
            }
        }
    }

    let total = rows.len();
    if device.is_some() { rows.retain(|_, row| !row.peers.is_empty()); }
    let mut rows: Vec<_> = rows.into_iter().collect();
    for (_, row) in &mut rows {
        row.peers.sort_by(|a, b| {
            (!a.selected, &a.device, a.protocol).cmp(&(!b.selected, &b.device, b.protocol))
        });
    }
    rows.sort_by_cached_key(|(route, row)| {
        let in_use = row.peers.iter().any(|p| p.selected);
        let active_direct = in_use && matches!(route, Route::Direct(..));
        let rtt = row.latency(route).and_then(|(_, ms)| ms);
        (!active_direct, rtt.is_none(), rtt, !in_use, row.peers.is_empty())
    });
    Nodes { devices, rows, total }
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
            let overview = NetworkOverview {
                peers: Some(vec![
                    NetworkPeer {
                        platform: paxri_config::DevicePlatform::Unknown,
                        name: "Desk",
                        key: "work",
                        connections: &laptop,
                    },
                    NetworkPeer {
                        platform: paxri_config::DevicePlatform::Unknown,
                        name: "Desk",
                        key: "home",
                        connections: &other,
                    },
                ]),
                relays: Some(&node),
                ..Default::default()
            };
            let home = collect(&overview, Some("home"));
            assert_eq!(home.total, 2);
            assert_eq!(home.rows.len(), 1);
            assert!(matches!(home.rows[0].0, Route::Relay(_)));
            assert_eq!(home.rows[0].1.peers.len(), 1);
            assert_eq!(home.rows[0].1.peers[0].device, "Desk (home)");
            assert_eq!(home.devices["work"], "Desk (work)");
            let rows = collect(&overview, None).rows;
            assert_eq!(rows.len(), 2);
            assert!(rows[0].1.peers.iter().any(|p| p.selected));
            assert_eq!(matches!(rows[0].0, Route::Direct(..)), direct_selected);
            let (key, direct_row) = rows
                .iter()
                .find(|(k, _)| matches!(k, Route::Direct(..)))
                .unwrap();
            assert!(key.fields().contains(&("Local route".into(), "System".into())));
            assert_eq!(direct_row.peers[0].selected, direct_selected);
            assert_eq!(direct_row.latency(key), Some(("Peer RTT", Some(8))));
            let (key, relay_row) = rows
                .iter()
                .find(|(k, _)| matches!(k, Route::Relay(_)))
                .unwrap();
            assert_eq!(relay_row.probe.as_ref().unwrap().rtt, Some(3));
            assert_eq!(relay_row.latency(key), Some(("Node RTT", Some(3))));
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
    fn node_rtt_orders_turn_and_native_relays_across_standby_and_unused_nodes() {
        use paxri_core::connection::TurnProbe;
        let relays = [("busy", Some(90)), ("slow", Some(50)), ("fast", Some(10)), ("unknown", None)]
            .map(|(host, rtt_ms)| RelayNodeStatus {
                url: format!("https://{host}.test/").parse().unwrap(),
                rtt_ms, checked_at_ms: Some(1), connected: true, routes: None,
            });
        let turn = NodeList::Turn.parse("turn:t.test:3478").unwrap();
        let probes = [(turn.clone(), TurnProbe {
            rtt_ms: Some(20), checked_at_ms: Some(1), routes: None,
        })].into();
        let mut conn = connection("Shared connection", "relay", relays[0].url.as_str());
        conn.path_candidates = serde_json::from_value(json!([
            {"kind":"relay","address":relays[0].url,"selected":true,"rtt_ms":200},
            {"kind":"relay","address":relays[1].url,"selected":false,"rtt_ms":100}
        ])).unwrap();
        let rows = collect(&NetworkOverview {
            peers: Some(vec![NetworkPeer {
                platform: paxri_config::DevicePlatform::Unknown, name: "Desk", key: "desk",
                connections: std::slice::from_ref(&conn),
            }]),
            relays: Some(&relays),
            turn_probes: Some(&probes),
            ..Default::default()
        }, None).rows;
        let relay = |i: usize| Route::Relay(relays[i].url.clone());
        assert_eq!(rows.into_iter().map(|(route, _)| route).collect::<Vec<_>>(),
            [relay(2), Route::Turn(turn), relay(1), relay(0), relay(3)]);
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
                platform: paxri_config::DevicePlatform::Unknown,
                name: "Phone",
                key: "phone",
                connections: &paths,
            }]),
            configured_turn: Some(&urls),
            ..Default::default()
        }, None).rows;
        assert_eq!(rows.len(), 3);
        let r = |target| &rows.iter().find(|(k, _)| *k == target).unwrap().1;
        assert!(r(Route::Turn(urls[0].clone())).peers.is_empty());
        let usage = &r(Route::Turn(urls[1].clone())).peers[0];
        assert_eq!(usage.rtt, Some(25));
        assert_eq!(usage.allocation, Some("192.0.2.9:41903"));
        assert_eq!(Route::selected(&paths[0]).0, Route::Turn(urls[1].clone()));
        assert_eq!(
            r(Route::Other(PathKind::Turn, "192.0.2.9:41904".into())).peers[0].protocol,
            "File transfer connection"
        );
    }
}
