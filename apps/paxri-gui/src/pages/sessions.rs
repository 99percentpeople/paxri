use super::{DevicesPane, overview};
use crate::{
    Dashboard, Workspace,
    components::{Icon, Ui},
};
use gpui::{prelude::*, *};
use paxri_control::{Status, terminal::managed::Request};
use paxri_ui::components::directory::{
    DeviceOption, DeviceSessions, SessionRow,
};
use paxri_ui::components::DropdownContent;
use paxri_ui::terminal::lifecycle::{SessionAction, SessionStatus};

impl Dashboard {
    pub(crate) fn show_sessions(&mut self, peer: Option<String>, cx: &mut Context<Self>) {
        self.session_filters.for_device(peer, cx);
        self.show_devices_pane(DevicesPane::Sessions, cx);
        self.refresh_hosted_sessions(true, cx);
    }

    pub(crate) fn refresh_hosted_sessions(&mut self, include_sidebar: bool, cx: &mut Context<Self>) {
        let all = include_sidebar || self.devices_pane == Some(DevicesPane::Sessions);
        let Some(status) = &self.status else { return };
        let path = self
            .active_address()
            .unwrap_or_else(paxri_ipc::default_endpoint);
        for (peer, id) in &status.peers {
            if !all
                && !matches!(&self.devices_pane, Some(DevicesPane::Peer(selected)) if selected == peer)
            {
                continue;
            }
            if !status.peer_online(peer)
                || !status
                    .peer_capabilities
                    .get(peer)
                    .is_some_and(|c| c.managed_terminals)
            {
                continue;
            }
            let sessions = self
                .terminal_sessions
                .entry(peer.clone().into())
                .or_insert_with(|| crate::workspace::PeerSessions::new(status, id));
            let Some(request) = sessions.listing.begin(sessions.list_revision) else {
                continue;
            };
            let gateway = status.device_id.clone();
            let ipc = status.local_endpoint.clone();
            let id = id.clone();
            let peer = peer.clone();
            let job = self.runtime.spawn({
                let peer = peer.clone();
                let path = path.clone();
                async move {
                    paxri_control::managed_terminal(&path, peer, Request::List)
                        .await.ok().map(|(_, keys)| keys)
                }
            });
            cx.spawn(async move |this, cx| {
                let result = job.await.ok().flatten();
                let _ = this.update(cx, |view, cx| {
                    if !view.status.as_ref().is_some_and(|s| {
                        s.device_id == gateway
                            && s.local_endpoint == ipc
                            && s.peers.get(&peer) == Some(&id)
                    }) {
                        return;
                    }
                    if let Some(sessions) = view.terminal_sessions.get_mut(peer.as_str()) {
                        let Some(revision) = sessions.listing.finish(request) else { return };
                        if sessions.list_revision != revision {
                            view.refresh_hosted_sessions(false, cx);
                            return;
                        }
                        sessions.list_failed = result.is_none();
                        sessions.listed = true;
                        if let Some(keys) = result {
                            if let Err(e) = view.session_titles.retain(&sessions.title_scope, |key| keys.contains(&key) || sessions.has_live_view(key, cx)) {
                                eprintln!("Cleaning up session titles: {e}");
                            }
                            sessions.hosted = keys;
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub(super) fn sessions_page(
        &self,
        status: &Status,
        ui: Ui,
        cx: &mut Context<Self>,
    ) -> (Div, Option<AnyElement>) {
        let filters = &self.session_filters;
        let query = filters.query(cx);
        let devices: Vec<DeviceOption> = status
            .peers
            .keys()
            .map(|name| {
                (
                    name.clone(),
                    status.peer_display_name(name).to_owned(),
                    status.peer_platform(name),
                )
            })
            .collect();
        let directory = filters.scope.collect(&devices, &query, |(alias, _, _)| {
            let peer: SharedString = alias.clone().into();
            let sessions = self.terminal_sessions.get(&peer).filter(|_| status.peer_online(alias));
            DeviceSessions {
                can_launch: status.can_open_shell(alias),
                loading: sessions.is_some_and(|s| s.listing.is_pending() && !s.listed),
                failed: sessions.is_some_and(|s| s.list_failed),
                entries: self.open_sessions(&peer, cx),
            }
        });
        let subtitle = directory.subtitle(false);
        let notice = directory.notice();
        let warning = directory.warning();
        let launcher = ui.session_launcher(directory.targets, |peer, window, cx| {
            if let Some(workspace) = window.root::<Workspace>().flatten() {
                workspace.update(cx, |v, cx| v.new_terminal(peer.clone().into(), window, cx));
            }
        });
        let mut rows = Vec::new();
        for (index, SessionRow { peer: alias, name, key, title, state, local }) in directory.rows.into_iter().enumerate() {
            let peer = SharedString::from(alias.to_owned());
            let actions = (local.is_some() || state == SessionStatus::Detached).then(|| {
                let id = SharedString::from(format!(
                    "session-actions-{alias}-{}-{}",
                    key.number, key.nonce
                ));
                let view = cx.weak_entity();
                let peer = peer.clone();
                let action = state.action();
                let act = move |w: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |v, cx| v.act_on_listed_session(&peer, key, action, w, cx));
                };
                let menu = DropdownContent::new();
                let content = match action {
                    SessionAction::End => menu.end_session(act),
                    SessionAction::Cancel => menu.item("cancel-session", Icon::Close.label("Cancel session"), act),
                    SessionAction::Close => menu.item("close-session", Icon::Close.label("Close session"), act),
                };
                ui.actions_menu(id, format!("Actions for {title}").into(), content)
            });
            rows.push(ui.session_row(
                alias,
                name,
                key,
                title,
                state,
                index > 0,
                actions,
                move |_, w, cx| {
                    if let Some(ws) = w.root::<Workspace>().flatten() {
                        ws.update(cx, |v, cx| v.show_terminal(peer.clone(), key, w, cx));
                    }
                },
            ));
        }
        let section = ui
            .section()
            .child(filters.controls(&devices, |v| &mut v.session_filters, cx))
            .when_some(warning, |section, message| section.child(ui.muted(message)))
            .when_some(notice, |d, state| d.child(state.render(ui)))
            .when(!rows.is_empty(), |page| {
                page.child(ui.grouped_card().children(rows))
            });
        (
            overview()
                .py_2()
                .child(ui.page_heading(Icon::Terminal, "Sessions", subtitle))
                .child(ui.separator())
                .child(section),
            launcher,
        )
    }
}
