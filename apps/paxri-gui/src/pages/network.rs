use crate::{Dashboard, components::{Ui, dock::DockPanel}};
use gpui::*;
use paxri_control::Command;
use paxri_pages::network::{NetworkAction, NetworkOverview, NetworkPeer, go_to_latest_button};

impl Dashboard {
    pub(super) fn network_log_notice(&self, status: Option<&paxri_control::Status>) -> Option<&'static str> {
        match status {
            None => Some("Gateway offline. Showing the last received events."),
            Some(s) if !s.network_log => Some("Update the gateway to see connection logs."),
            Some(_) if !self.network_log_online => Some("Connecting to the gateway log…"),
            Some(_) => None,
        }
    }

    pub(super) fn network_status(
        &self,
        status: Option<&paxri_control::Status>,
        ui: Ui,
        width: Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> DockPanel {
        let relays = status.and_then(|s| s.relays.as_ref());
        let peers = status.and_then(|s| {
            let all = s.peer_connections.as_ref()?;
            let mut seen = std::collections::BTreeSet::new();
            Some(
                s.peers
                    .iter()
                    .filter(|(_, id)| seen.insert(*id))
                    .map(|(alias, id)| NetworkPeer {
                        key: id,
                        platform: s.peer_platform(alias),
                        name: s.peer_display_name(alias),
                        connections: all.get(alias).map(Vec::as_slice).unwrap_or_default(),
                    })
                    .collect(),
            )
        });
        let turn = status.and_then(|s| s.turn.as_ref());
        let data = NetworkOverview {
            peers,
            relays: relays.map(|r| r.nodes.as_slice()),
            directory: relays.and_then(|r| r.directory.as_ref()),
            configured_turn: relays.and_then(|r| r.turn_urls.as_deref()),
            turn_enabled: turn.map(|t| t.enabled),
            turn_probes: turn.and_then(|t| t.probes.as_ref()),
        };
        let notice = self.network_log_notice(status);
        let view = cx.entity().downgrade();
        let progress = self.network_page.render_position(window, cx);
        let content = self.network_page.render(
            data,
            notice,
            progress,
            &self.network_search,
            width,
            ui,
            cx,
            move |action, _, cx| {
                let _ = view.update(cx, |v, cx| {
                    if matches!(action, NetworkAction::Refresh) {
                        v.send(Command::RefreshNodeDirectories, cx);
                    } else {
                        v.network_page.apply(action);
                        cx.notify();
                    }
                });
            },
        );
        DockPanel::fill(content).with_action(self.network_page.show_latest_action(progress).then(|| {
            go_to_latest_button(ui).on_click(cx.listener(|v, _, _, cx| {
                v.network_page.apply(NetworkAction::Latest);
                cx.notify();
            })).into_any_element()
        }))
    }
}
