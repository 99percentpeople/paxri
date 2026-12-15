//! Human-readable reports for the management commands.
mod table;

use table::Report;
use paxri_control::{Direction, PairingStatus, PeerConnection, PeerStatus, Status};

fn connection_row(link: &PeerConnection) -> [String; 4] {
    let path = link.path.label();
    let path = match link.protocol.as_str() {
        "" | "Shared connection" => path.to_owned(),
        protocol => format!("{path} ({protocol})"),
    };
    let rtt = link.rtt_ms.map_or_else(|| "-".into(), |ms| ms.to_string());
    let streams = link.stream_labels().collect::<Vec<_>>().join(", ");
    [
        path,
        link.address.as_deref().unwrap_or("-").into(),
        rtt,
        if streams.is_empty() {
            "-".into()
        } else {
            streams
        },
    ]
}

fn peer_labels(status: &Status) -> impl Fn(&str) -> String {
    let mut counts = std::collections::BTreeMap::new();
    for name in status.peer_device_names.values() {
        *counts.entry(name.as_str()).or_insert(0usize) += 1;
    }
    move |alias| {
        let name = status.peer_display_name(alias);
        // Never suggest a name that selects another alias or looks like an ID.
        if name.is_empty() || status.peers.contains_key(name) || paxri_config::peer_id::is_id_selector(name) {
            alias.to_owned()
        } else if counts.get(name).copied().unwrap_or_default() > 1 {
            format!("{name} ({alias})")
        } else {
            name.to_owned()
        }
    }
}

pub(super) fn status(status: &Status) -> String {
    let mut report = Report::new();
    report.heading("Gateway");
    let mut fields = vec![
        ("Name", status.display_name()),
        ("Device ID", &status.device_id),
    ];
    let config = status
        .config_path
        .as_deref()
        .map(|path| path.to_string_lossy());
    if let Some(path) = config.as_deref() {
        fields.push(("Config", path));
    }
    report.fields(&fields);

    let peer_label = peer_labels(status);
    let mut peers = Vec::new();
    let mut connections = Vec::new();
    let mut short_ids = status.short_peer_ids();
    for (name, _) in status.peers_by_last_change() {
        let paths = status.connections_for(name);
        let label = peer_label(name);
        peers.push([
            label.clone(),
            status.peer_platform(name).label().into(),
            status.peer_state(name).into(),
            short_ids
                .remove(name.as_str())
                .unwrap_or_else(|| "-".into()),
        ]);
        for link in paths.unwrap_or_default() {
            let [path, address, rtt, streams] = connection_row(link);
            connections.push([label.clone(), path, address, rtt, streams]);
        }
    }
    report.table(
        "Paired devices",
        ["NAME", "SYSTEM", "STATE", "SHORT ID"],
        peers,
    );
    if !connections.is_empty() {
        report.table(
            "Connections",
            ["PEER", "PATH", "ADDRESS", "RTT (ms)", "STREAMS"],
            connections,
        );
    }
    forward_table(&mut report, status, &peer_label);
    report.text
}

pub(super) fn peer(snapshot: &PeerStatus) -> String {
    let mut report = Report::new();
    report.heading("Paired device");
    let name = snapshot.device_name.as_deref().filter(|s| !s.is_empty()).unwrap_or(&snapshot.peer);
    let mut fields = vec![("Name", name)];
    if name != snapshot.peer && snapshot.peer != snapshot.device_id {
        fields.push(("Alias", &snapshot.peer));
    }
    fields.extend([
        ("System", snapshot.platform.label()),
        ("Device ID", snapshot.device_id.as_str()),
        ("State", snapshot.state.as_str()),
    ]);
    report.fields(&fields);
    if let Some(paths) = snapshot.connections.as_ref().filter(|links| !links.is_empty()) {
        let rows = paths.iter()
            .map(|link| {
                let (sent, received) = match link.traffic {
                    Some(t) => (t.sent_bytes.to_string(), t.received_bytes.to_string()),
                    None => ("-".into(), "-".into()),
                };
                let [path, address, rtt, streams] = connection_row(link);
                [path, address, sent, received, rtt, streams]
            })
            .collect();
        report.table(
            "Connections",
            ["PATH", "ADDRESS", "SENT (B)", "RECEIVED (B)", "RTT (ms)", "STREAMS"],
            rows,
        );
    }
    report.text
}

fn forward_table(report: &mut Report, status: &Status, peer_label: &impl Fn(&str) -> String) {
    let local = status.forwards.iter().map(|(id, rule)| (None, id, rule));
    let shared = status.peer_forwards.iter().flat_map(|d| &d.rules)
        .flat_map(|(owner, rules)| rules.iter().map(move |(id, rule)| (Some(owner.as_str()), id, rule)));
    let rows = local.chain(shared)
        .map(|(owner, id, rule)| {
            let direction = match rule.direction {
                Direction::Local => "Forward",
                Direction::Remote => "Reverse",
            };
            [
                id.clone(),
                rule.name.as_deref().unwrap_or("-").into(),
                owner.map_or_else(|| "This device".into(), peer_label),
                direction.into(),
                rule.protocol.label().into(),
                peer_label(&rule.peer),
                rule.bound.as_ref().unwrap_or(&rule.listen).clone(),
                rule.target.clone(),
                rule.state().into(),
            ]
        })
        .collect();
    report.table(
        "Forwarding rules",
        [
            "ID",
            "NAME",
            "OWNER",
            "DIRECTION",
            "PROTOCOL",
            "PEER",
            "LISTEN",
            "DESTINATION",
            "STATE",
        ],
        rows,
    );
}

pub(super) fn forwards(status: &Status) -> String {
    let mut report = Report::new();
    let peer_label = peer_labels(status);
    forward_table(&mut report, status, &peer_label);
    if let Some(directory) = &status.peer_forwards {
        for (peer, error) in &directory.errors {
            report.line(&format!("{}: {error}", peer_label(peer)));
        }
    }
    report.text
}

pub(super) fn pairing(pairing: &PairingStatus) -> String {
    let mut report = Report::new();
    if !pairing.incoming.is_empty() {
        let short_ids = paxri_config::peer_id::unique_prefixes(
            pairing.incoming.iter().map(|peer| peer.device_id.as_str()),
        );
        let rows = pairing
            .incoming
            .iter()
            .map(|peer| {
                let short = short_ids
                    .get(&peer.device_id.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_else(|| {
                        paxri_config::peer_id::default_prefix(&peer.device_id).to_owned()
                    });
                [peer.name.clone(), peer.platform.label().into(), short]
            })
            .collect();
        report.table(
            "Incoming pairing requests",
            ["NAME", "SYSTEM", "SHORT ID"],
            rows,
        );
    }
    if let Some(id) = &pairing.outgoing {
        report.line(&format!(
            "Waiting for approval from {}",
            paxri_config::peer_id::default_prefix(id)
        ));
    }
    if let Some(message) = &pairing.message {
        report.line(message);
    }
    if report.text.is_empty() {
        report.line("No pairing in progress.");
    }
    report.text
}

#[cfg(test)]
mod tests {
    use super::*;
    use paxri_control::{ForwardDirectory, ForwardStatus};
    use serde_json::json;

    #[test]
    fn reports_use_device_names_without_changing_aliases() {
        let alias = "Device abcd1234";
        let name = "张的手机";
        let mut data = Status::default();
        data.peers.insert(alias.into(), "abcd1234".repeat(8));
        data.peer_device_names.insert(alias.into(), name.into());
        let link = serde_json::from_value(json!({"protocol": "", "path": "direct"})).unwrap();
        data.peer_connections = Some([(alias.into(), vec![link])].into());
        let rule: ForwardStatus = serde_json::from_value(json!({"peer": alias, "listen": "8080"})).unwrap();
        data.forwards.insert("web".into(), rule.clone());
        let mut directory = ForwardDirectory::default();
        directory.rules.insert(alias.into(), [("test".into(), rule)].into());
        data.peer_forwards = Some(directory);

        let text = status(&data);
        assert_eq!(text.matches(name).count(), 5, "{text}");
        assert!(!text.contains(alias));
        assert!(text.contains("This device"));
        assert_eq!(data.forwards["web"].peer, alias);
        assert_eq!(data.resolve_peer(name).unwrap().0, alias);
        assert_eq!(data.resolve_peer("abcd").unwrap().0, alias);
        data.peer_device_names.clear();
        assert!(status(&data).contains(alias));
    }

    #[test]
    fn labels_respect_saved_aliases_and_reserved_ids() {
        let mut data = Status::default();
        data.peers.insert("Studio".into(), "abcd".repeat(16));
        data.peers.insert("Studio-2".into(), "ef01".repeat(16));
        for reserved in ["Studio", "abcd", "deadbeef"] {
            data.peer_device_names.insert("Studio-2".into(), reserved.into());
            assert_eq!(peer_labels(&data)("Studio-2"), "Studio-2");
            assert_ne!(data.resolve_peer(reserved).ok().map(|p| p.0), Some("Studio-2"));
        }
        for alias in data.peers.keys() {
            data.peer_device_names.insert(alias.clone(), "Phone".into());
        }
        assert!(data.resolve_peer("Phone").unwrap_err().to_string().contains("short device ID"));
        let label = peer_labels(&data);
        assert_ne!(label("Studio-2"), label("Studio"));
    }

    #[test]
    fn peer_detail_keeps_the_alias_and_accepts_older_replies() {
        let mut snapshot: PeerStatus = serde_json::from_value(json!({
            "peer": "phone", "device_id": "abcd".repeat(16), "platform": "android", "state": "Connected"
        })).unwrap();
        assert!(peer(&snapshot).contains("phone"));
        snapshot.device_name = Some("Xiaomi 14 Pro".into());
        let text = peer(&snapshot);
        assert!(text.contains("Xiaomi 14 Pro") && text.contains("Alias") && text.contains("phone"));
    }
}
