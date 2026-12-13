use super::{Command, Dashboard, Status};
use gpui::Context;
use tokio::io::AsyncReadExt as _;

impl Dashboard {
    pub(super) fn peer_online(&self, peer: &str) -> bool {
        self.status.as_ref().is_some_and(|s| s.peer_online(peer))
    }

    pub(super) fn can_open_shell(&self, peer: &str) -> bool {
        !self.updates.installing() && self.status.as_ref().is_some_and(|s| s.can_open_shell(peer))
    }

    pub(super) fn sync_network_log(&mut self, cx: &mut Context<Self>) {
        let address = self
            .status
            .as_ref()
            .filter(|s| s.network_log)
            .and_then(|s| s.local_endpoint.clone());
        self.watch_network_log_at(address, cx);
    }

    pub(super) fn watch_network_log(&mut self, status: &Status, cx: &mut Context<Self>) {
        let address = status
            .local_endpoint
            .clone()
            .filter(|_| status.network_log);
        self.watch_network_log_at(address, cx);
    }

    fn watch_network_log_at(
        &mut self,
        address: Option<paxri_control::Endpoint>,
        cx: &mut Context<Self>,
    ) {
        let Some(address) = address.filter(|_| {
            matches!(
                self.devices_pane,
                Some(crate::pages::DevicesPane::Network | crate::pages::DevicesPane::Peer(_))
            ) && crate::Workspace::shows_devices(&cx.entity(), cx)
        }) else {
            self.network_watch = None;
            self.network_log_online = false;
            return;
        };
        if self.network_watch.as_ref().is_some_and(|(path, _)| *path == address) { return; }
        self.network_log_online = false;
        let (sender, receiver) = async_channel::bounded(2);
        let path = address.clone();
        self.runtime.spawn(async move {
            let Ok(mut stream) = (tokio::select! {
                _ = sender.closed() => return,
                result = paxri_control::watch_network_log(&path) => result,
            }) else { return; };
            loop {
                tokio::select! {
                    _ = sender.closed() => return,
                    result = paxri_control::read_network_log(&mut stream) => match result {
                        Ok(rows) => if sender.send(rows).await.is_err() { return; },
                        Err(_) => return,
                    }
                }
            }
        });
        let watch = cx.spawn(async move |this, cx| {
            let mut first = true;
            while let Ok(rows) = receiver.recv().await {
                if this.update(cx, |v, cx| {
                    let active_peer = match &v.devices_pane {
                        Some(crate::pages::DevicesPane::Peer(alias)) => {
                            v.status.as_ref().and_then(|s| s.peers.get(alias).map(String::as_str))
                        }
                        _ => None,
                    };
                    let changed = v.network_page.receive_for_peer(rows, first, active_peer);
                    let went_online = !std::mem::replace(&mut v.network_log_online, true);
                    if changed || went_online {
                        cx.notify();
                    }
                }).is_err() { return; }
                first = false;
            }
            let _ = this.update(cx, |v, cx| {
                v.network_watch = None;
                v.network_log_online = false;
                cx.notify();
            });
        });
        self.network_watch = Some((address.clone(), watch));
    }

    pub(super) fn watch_presence(&mut self, status: &Status, cx: &mut Context<Self>) {
        let Some(address) = status.local_endpoint.as_ref().filter(|_| status.peer_presence) else {
            self.presence_watch = None;
            return;
        };
        if self
            .presence_watch
            .as_ref()
            .is_some_and(|(path, _)| path == address)
        {
            return;
        }
        let (notify, events) = async_channel::bounded(1);
        let path = address.clone();
        self.runtime.spawn(async move {
            let subscription = paxri_control::watch_peer_connections(&path).await;
            let Ok(mut stream) = subscription else {
                return;
            };
            loop {
                tokio::select! {
                    _ = notify.closed() => return,
                    byte = stream.read_u8() => {
                        if byte.is_err() { return; }
                        let _ = notify.try_send(());
                    }
                }
            }
        });
        let watch = cx.spawn(async move |this, cx| {
            while events.recv().await.is_ok() {
                if this
                    .update(cx, |view, cx| {
                        if view.busy {
                            view.refresh_presence = true;
                        } else {
                            view.send(Command::Status, cx);
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |view, _| view.presence_watch = None);
        });
        self.presence_watch = Some((address.clone(), watch));
    }
}
