//! Network status and local gateway diagnostics shared by desktop and Android.
mod inventory;
mod page;
mod routes;
pub use page::{
    NetworkAction, NetworkPage, NetworkSearch, NetworkTab, NodeFilter, NodeUsageFilter,
    go_to_latest_button,
};
use paxri_config::{
    Url,
    nodes::{DirectoryStatus, SourceStatus},
};
use paxri_core::connection::{RelayNodeStatus, TurnProbes};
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

fn matches_query(query: &str, text: impl FnOnce() -> String) -> bool {
    if query.is_empty() { return true; }
    let text = text().to_lowercase();
    query.split_whitespace().all(|term| text.contains(term))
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

#[cfg(test)]
mod tests {
    use super::{RelayNodeStatus, relay_state};
    use crate::connections::latency_label;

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
