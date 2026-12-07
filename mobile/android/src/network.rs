use super::*;
use paxri_pages::network::{NetworkAction, NetworkOverview, NetworkPeer};

impl Mobile {
    pub(super) fn editing_hidden_network_search(&self) -> bool {
        self.editing_input.as_ref().is_some_and(|input| {
            (input == &self.network_search.nodes || input == &self.network_search.logs)
                && Some(input) != self.network_search.active(self.network_page.tab)
        })
    }

    pub(super) fn network_status(
        &self, ui: Ui, window: &Window, cx: &Context<Self>,
    ) -> (AnyElement, Option<views::FloatingAction>) {
        let progress = self.network_drag.as_ref().map_or_else(
            || self.network_page.render_position(window, cx),
            navigation::NetworkDrag::tab_fraction,
        );
        let live = self.client.is_some() && self.gateway_status.is_running();
        let data = NetworkOverview {
            peers: (live && self.presence.directory.is_some()).then(|| {
                self.peers
                    .iter()
                    .map(|(id, peer)| NetworkPeer {
                        key: id,
                        platform: peer.platform,
                        name: &peer.name,
                        connections: self.presence.paths_for(id).unwrap_or_default(),
                    })
                    .collect()
            }),
            directory: live.then_some(self.presence.directory.as_ref()).flatten(),
            relays: live.then_some(self.presence.relays.as_slice()),
            configured_turn: self
                .gateway_status
                .native()
                .and_then(|n| n.turn.urls.as_deref()),
            turn_enabled: self.gateway_status.native().map(|n| n.turn.enabled),
            turn_probes: live.then_some(&self.presence.turn_probes),
        };
        let view = cx.entity().downgrade();
        let page = self.network_page.render(
            data,
            (!live).then_some("Gateway offline. Showing the last received events."),
            progress,
            &self.network_search,
            window.viewport_size().width,
            ui,
            cx,
            move |action, window, cx| {
                let _ = view.update(cx, |v, cx| {
                    if matches!(action, NetworkAction::Refresh) {
                        if let Some(client) = &v.client {
                            client.refresh_directories();
                        }
                    } else {
                        v.network_page.apply(action);
                        if v.editing_hidden_network_search() {
                            v.dismiss_keyboard(Some(window), cx);
                        }
                        cx.notify();
                    }
                });
            },
        );
        let action = self.network_page.show_latest_action(progress).then_some(views::FloatingAction::LatestLog);
        (page.into_any_element(), action)
    }
}
