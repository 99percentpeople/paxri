use super::{home::DevicesPane, overview};
use crate::{
    Dashboard, Workspace,
    components::{
        Button,
        ButtonVariant::Destructive,
        Dialog, DialogContent, DialogMode, DialogSuccess, Toast, Ui,
    },
};
use gpui::{prelude::*, *};
use paxri_control::{Command, DevicePlatform, Status};
use paxri_pages::{
    connections::{DeviceConnectionView, reconnect_toast},
    devices::{self, DeviceCounts},
};

impl Dashboard {
    pub(super) fn device_counts(&self, peer: &str, status: &Status) -> DeviceCounts {
        let online = status.peer_online(peer);
        let sessions = if !status.peer_platform(peer).supports_shell(status.peer_capabilities.get(peer).copied()) {
            Some(0)
        } else {
            self.terminal_sessions.get(peer)
                .filter(|s| online && s.listed && !s.list_failed)
                .map(|s| s.hosted.len())
        };
        let local = status.forwards.values().filter(|f| f.peer == peer).count();
        let forwards = if !status.peer_supports_forward_rules(peer) {
            Some(local)
        } else {
            status.peer_forwards.as_ref().filter(|_| online)
                .and_then(|d| d.rules.get(peer))
                .map(|rules| local + rules.len())
        };
        DeviceCounts { sessions, forwards }
    }

    pub(super) fn new_session(&self, peer: &str, ui: Ui) -> Button {
        let peer = SharedString::from(peer.to_owned());
        devices::new_session_button(ui)
            .on_click(move |_, w, cx| {
                if let Some(workspace) = w.root::<Workspace>().flatten() {
                    workspace.update(cx, |v, cx| v.new_terminal(peer.clone(), w, cx));
                }
            })
    }


}

impl Dashboard {
    fn reconnect_peer(
        &mut self,
        peer: String,
        display_name: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.reconnecting_peers.insert(peer.clone()) {
            return;
        }
        let target_window = window.window_handle();
        Toast::show(format!("Reconnecting to {display_name}…"), target_window, cx);
        let path = self
            .active_address()
            .unwrap_or_else(paxri_ipc::default_endpoint);
        let request_peer = peer.clone();
        let job = self.runtime.spawn(async move {
            paxri_control::request(&path, Command::ReconnectPeer { peer: request_peer }).await
        });
        cx.spawn(async move |this, cx| {
            let result = job
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| format!("{e:#}")));
            let _ = this.update(cx, |view, cx| {
                view.reconnecting_peers.remove(&peer);
                match result {
                    Ok(mut status) => {
                        let conns = status
                            .connections_for(&peer)
                            .map(<[_]>::to_vec)
                            .unwrap_or_default();
                        let label = status.peer_display_name(&peer).to_owned();
                        if status.peer_forwards.is_none()
                            && let Some(old) = &mut view.status
                            && old.device_id == status.device_id
                            && old.local_endpoint == status.local_endpoint
                            && old.peers == status.peers
                        {
                            status.peer_forwards = old.peer_forwards.take();
                        }
                        let paths = status.peer_connections.iter().flatten().filter_map(
                            |(alias, paths)| {
                                Some((status.peers.get(alias)?.as_str(), paths.as_slice()))
                            },
                        );
                        view.connection_history.record(paths);
                        view.sync_peer_connections(&status, cx);
                        view.status = Some(status);
                        view.refresh_hosted_sessions(true, cx);
                        view.refresh_forward_directory(cx);
                        Toast::show(reconnect_toast(&label, &conns), target_window, cx);
                        cx.notify();
                    }
                    Err(error) => {
                        if !view.busy {
                            view.send(Command::Status, cx);
                        } else {
                            view.refresh_presence = true;
                        }
                        Toast::show(
                            format!("Could not reconnect to {display_name}: {error}"),
                            target_window,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    fn confirm_unpair(&self, peer: &str, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let peer = peer.to_owned();
        let id = id.to_owned();
        let dashboard = cx.entity();
        Dialog::open(
            window,
            cx,
            DialogMode::Modal,
            "Unpair device?",
            size(px(440.), px(252.)),
            dashboard,
            None,
            move |dashboard, ui, cx| {
                let display_name = dashboard.status.as_ref()
                    .map_or(peer.as_str(), |s| s.peer_display_name(&peer));
                let name = peer.clone();
                let expected = id.clone();
                let body = div().flex().flex_col().gap_2()
                    .child(format!("Unpair this device and {display_name}?"))
                    .child(ui.muted("This device closes its connections and removes the pairing and its forwarding rules. It tries to notify the other device for up to two minutes."));
                DialogContent::new(body, "Cancel").action(
                    ui.button(Destructive, "confirm-unpair", "Unpair device")
                        .on_click(cx.listener(move |v, _, w, cx| {
                            v.send_from_dialog(
                                Command::Unpair {
                                    peer: name.clone(),
                                    expected_id: Some(expected.clone()),
                                },
                                w,
                                DialogSuccess::Close,
                                cx,
                            );
                        })),
                )
            },
        );
    }

    pub(super) fn device_detail(
        &self,
        peer: &str,
        status: &Status,
        ui: Ui,
        width: Pixels,
        cx: &mut Context<Self>,
    ) -> Div {
        let Some(id) = status.peers.get(peer) else { return overview() };
        let short = status.short_peer_ids().remove(peer).unwrap_or_else(|| id.clone());
        let name = status.peer_display_name(peer);
        let reconnect_view = cx.weak_entity();
        let reconnect_peer = peer.to_owned();
        let reconnect_name = name.to_owned();
        let unpair_view = cx.weak_entity();
        let selected = peer.to_owned();
        let expected = id.clone();
        let menu = devices::device_actions(
            ui,
            SharedString::from(format!("device-actions-{id}")),
            name,
            move |w, cx| {
                let _ = reconnect_view.update(cx, |v, cx| {
                    v.reconnect_peer(reconnect_peer.clone(), reconnect_name.clone(), w, cx)
                });
            },
            move |w, cx| {
                let _ = unpair_view.update(cx, |v, cx| v.confirm_unpair(&selected, &expected, w, cx));
            },
        );
        let header = devices::device_heading(
            ui,
            None,
            name.to_owned().into(),
            status.peer_platform(peer),
            Some((id, short)),
        ).child(menu);
        let counts = self.device_counts(peer, status);
        let show_forwards = counts.forwards.is_some_and(|n| n > 0)
            || status.peer_platform(peer) == DevicePlatform::Android
            || status.peer_supports_forward_rules(peer);
        let selected = peer.to_owned();
        let session_peer = peer.to_owned();
        let log_peer = id.clone();
        let conn_view = cx.weak_entity();
        let dev_view = cx.weak_entity();
        let mono = cx
            .global::<crate::theme::fonts::MonospaceFonts>()
            .default
            .font
            .clone();
        let connection = self.connection_history.device_section(
            DeviceConnectionView {
                peer_id: id,
                paths: status.connections_for(peer).unwrap_or_default(),
                state: status.peer_state(peer),
                log_notice: self.network_log_notice(Some(status)),
                compact: width <= px(480.),
                mono,
            },
            ui,
            |scope| self.network_page.recent_route_events(scope, 3),
            move |scope, _, cx| {
                let _ = conn_view.update(cx, |v, cx| {
                    v.network_search.logs.update(cx, |f, cx| f.set_text("", cx));
                    v.network_page.open_connection_logs(scope);
                    v.show_devices_pane(DevicesPane::Network, cx);
                });
            },
            move |_, cx| {
                let _ = dev_view.update(cx, |v, cx| {
                    v.network_search.logs.update(cx, |f, cx| f.set_text("", cx));
                    v.network_page.open_device_logs(log_peer.clone());
                    v.show_devices_pane(DevicesPane::Network, cx);
                });
            },
        );
        let permissions = status.permissions.as_ref().map(|policy| {
            let view = cx.weak_entity();
            paxri_pages::settings::permissions::device_card(
                ui, policy, id,
                move |change, _, cx| {
                    let _ = view.update(cx, |v, cx| v.send(Command::SetPermission { change }, cx));
                },
                |w, cx| {
                    if let Some(workspace) = w.root::<Workspace>().flatten() {
                        workspace.update(cx, |v, cx| v.show_global_permissions(w, cx));
                    }
                },
            )
        });
        overview()
            .py_2()
            .child(header)
            .child(devices::device_detail_sections(
                ui,
                connection,
                permissions,
                counts,
                show_forwards,
                cx.listener(move |v, _, _, cx| v.show_sessions(Some(session_peer.clone()), cx)),
                cx.listener(move |v, _, _, cx| {
                    v.forward_filters.for_device(Some(selected.clone()), cx);
                    v.show_devices_pane(DevicesPane::Forwards, cx);
                }),
            ))
    }
}
