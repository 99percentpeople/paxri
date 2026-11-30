use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use async_channel::Sender;
use paxri_config::{Config, PendingUnpair};
use paxri_core::{
    PeerSession, StreamKind,
    connection::{PeerConnection, unix_time_ms},
};
use paxri_native::{
    EndpointTicket,
    gateway::{
        self, NativeTransport,
        pairing::{Decision, Incoming, Invitation, UnpairAck},
    },
};
use paxri_terminal::Frame;
use paxri_ui::terminal::lifecycle::PeerConnectionState;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, Notify, mpsc, oneshot, watch},
    time::timeout,
};

use crate::{AttachmentId, Emulator, GridSize, TerminalFont, Update, gateway::UpdateSink};

pub(super) struct HistoryLayout {
    pub size: GridSize,
    pub font: TerminalFont,
    pub palette: &'static paxri_ui::theme::TerminalPalette,
}

const ATTACH_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CREATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const HISTORY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECTION_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const SLOW_ATTACH_PROBE_DELAY: Duration = Duration::from_secs(3);

/// Raised when the underlying peer connection is closed or superseded by a newer one.
#[derive(Debug)]
pub(crate) struct ConnectionReplaced;

impl std::fmt::Display for ConnectionReplaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Terminal connection was replaced")
    }
}

impl std::error::Error for ConnectionReplaced {}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Peer {
    pub name: String,
    #[serde(default)]
    pub platform: paxri_config::DevicePlatform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<paxri_config::DeviceCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status_change_ms: Option<i64>,
    ticket: EndpointTicket,
    pub(super) generation: Option<String>,
}

pub type Peers = BTreeMap<String, Peer>;

pub fn load_saved_peers(dir: &Path) -> Peers {
    match std::fs::read(dir.join("peers.json")) {
        Ok(bytes) => serde_json::from_slice::<SavedDevices>(&bytes)
            .map(|devices| devices.peers)
            .unwrap_or_default(),
        Err(_) => Peers::new(),
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SavedDevices {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending_unpairs: BTreeMap<String, PendingUnpair>,
    // Device IDs are the top-level keys in existing peers.json files.
    #[serde(flatten)]
    peers: Peers,
}

#[derive(Default)]
pub struct Presence {
    pub paths: BTreeMap<String, Vec<PeerConnection>>,
    pub states: BTreeMap<String, PeerConnectionState>,
    pub changed_at: BTreeMap<String, i64>,
}

impl Presence {
    pub fn paths_for(&self, id: &str) -> Option<&[PeerConnection]> {
        self.paths.get(id).map(Vec::as_slice)
    }

    pub fn state_for(&self, id: &str) -> PeerConnectionState {
        self.states.get(id).copied().unwrap_or_default()
    }

    pub fn online(&self, id: &str) -> bool {
        self.state_for(id).is_connected()
    }
}

#[derive(Clone, Default, PartialEq)]
struct ViewedPage {
    peer: Option<String>,
    list_interval: Option<Duration>,
}

pub struct Client {
    viewed_peer: watch::Sender<ViewedPage>,
    transport: Arc<NativeTransport>,
    device_id: String,
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    router: iroh::protocol::Router,
    devices_io: Mutex<()>,
    devices: Mutex<SavedDevices>,
    probing: std::sync::Mutex<BTreeMap<usize, watch::Receiver<Option<bool>>>>,
    relay_url: Option<String>,
    file: PathBuf,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

impl Peer {
    pub fn supports_forward_rules(&self) -> bool {
        self.platform.supports_forward_rules(self.capabilities)
    }

    pub fn supports_creating_forward_rules(&self) -> bool {
        self.supports_forward_rules() && self.capabilities.is_some_and(|c| c.create_forward_rules)
    }

    pub fn supports_shell(&self) -> bool {
        self.platform.supports_shell(self.capabilities)
    }
}

fn config(devices: &SavedDevices, relay_url: Option<&str>) -> Result<Arc<Config>> {
    let entries: BTreeMap<_, _> = devices.peers
        .iter()
        .map(|(id, peer)| {
            let entry = serde_json::json!({
                "endpoint_id": id, "ticket": peer.ticket.to_string(), "pairing_id": peer.generation
            });
            (id, entry)
        })
        .collect();
    Ok(Arc::new(serde_json::from_value(serde_json::json!({
        "version": 1, "native": {"upnp": false, "relay_url": relay_url},
        "peers": entries, "pending_unpairs": devices.pending_unpairs
    }))?))
}

fn write_devices_file(file: &Path, devices: &SavedDevices) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(file.parent().unwrap())?;
    serde_json::to_writer(temp.as_file_mut(), devices)?;
    temp.as_file().sync_all()?;
    temp.persist(file)?;
    Ok(())
}

impl Client {
    pub async fn manage_forward(
        &self,
        peer_id: &str,
        name: &str,
        action: paxri_control::PeerForward,
    ) -> Result<paxri_control::forwarding::Rules> {
        let session = self.transport.online_session(peer_id)?;
        paxri_control::forwarding::query(name, session, action).await
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub async fn shutdown(&self) {
        let handles = std::mem::take(&mut *self.tasks.lock().expect("client tasks"));
        for handle in handles {
            handle.abort();
        }
        let _ = timeout(Duration::from_secs(3), self.router.shutdown()).await;
    }

    pub async fn start(
        dir: &Path,
        relay_url: Option<String>,
        updates: UpdateSink,
        connection_state: impl Fn(usize, usize) + Send + 'static,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(dir)?;
        let key = paxri_native::identity::init(&dir.join("device.key"))?;
        let file = dir.join("peers.json");
        let devices = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Reading saved devices")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => SavedDevices::default(),
            Err(e) => return Err(e.into()),
        };
        let (incoming, mut requests) = mpsc::channel(16);
        let (streams, mut unsolicited) = mpsc::channel(16);
        let (addresses, mut changes) = mpsc::channel(16);
        let (transport, router, _) = gateway::start(
            key,
            config(&devices, relay_url.as_deref())?,
            false,
            paxri_config::DeviceCapabilities {
                forward_rules: Some(false),
                ..Default::default()
            },
            incoming,
            streams,
            addresses,
        )
        .await?;
        let transport = Arc::new(transport);
        let device_id = transport.id().to_owned();
        let mut name = crate::DEVICE_NAME.subscribe();
        transport.set_device_name(name.borrow_and_update().effective());
        let mut info = transport.subscribe_device_info();
        let presence = tokio::spawn(transport.clone().announce_presence());
        let (viewed_peer, viewed) = watch::channel(ViewedPage::default());
        let client = Arc::new(Self {
            viewed_peer,
            transport,
            device_id,
            tasks: std::sync::Mutex::new(vec![presence]),
            router,
            devices_io: Mutex::new(()),
            devices: Mutex::new(devices),
            probing: Default::default(),
            relay_url,
            file,
        });
        let watch_task = tokio::spawn(Self::watch_connections(
            Arc::downgrade(&client),
            viewed,
            updates.clone(),
            connection_state,
        ));
        let unpair_task = tokio::spawn(Self::deliver_unpairs(
            Arc::downgrade(&client),
            client.transport.subscribe_config(),
        ));
        let weak = Arc::downgrade(&client);
        let event_task = tokio::spawn(async move {
            let mut flows = tokio::task::JoinSet::new();
            let slots = Arc::new(tokio::sync::Semaphore::new(
                paxri_config::limits::DEFAULT_MAX_CONCURRENT_STREAMS,
            ));
            let Some(client) = weak.upgrade() else { return };
            let config = client.transport.subscribe_config();
            let listeners = Arc::new(paxri_core::reverse::Listeners::new(
                config.clone(),
                slots.clone(),
            ));
            drop(client);
            loop {
                tokio::select! {
                    changed = name.changed() => {
                        if changed.is_err() { break; }
                        let Some(client) = weak.upgrade() else { break };
                        client.transport.set_device_name(name.borrow_and_update().effective());
                    }
                    request = requests.recv() => {
                        let Some(request) = request else { break };
                        match request {
                            Incoming::Join(request) => {
                                let reason = "Enter the computer’s pairing code on the phone.";
                                let _ = request.reply.send(Decision::Rejected(reason.into()));
                            }
                            Incoming::Unpair { authenticated_id, pairing_id, reply } => {
                                let Some(client) = weak.upgrade() else { break };
                                let result = client.remove(&authenticated_id, pairing_id.as_deref(), false).await;
                                if let Ok(UnpairAck::Cleared) = result {
                                    updates.send(Update::Devices(client.list().await)).await;
                                }
                                let _ = reply.send(result.map_err(|e| e.to_string()));
                            }
                        }
                    }
                    stream = unsolicited.recv() => {
                        let Some(request) = stream else { break };
                        let id = request.session.peer_id();
                        if !matches!(request.kind, StreamKind::Services | StreamKind::Listen) || !config.borrow().is_paired(&id) { continue; }
                        let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                        let mut cfg = config.clone();
                        let listeners = listeners.clone();
                        flows.spawn(async move {
                            let _permit = permit;
                            let current = cfg.clone();
                            tokio::select! {
                                biased;
                                _ = cfg.wait_for(|c| !c.is_paired(&id)) => {}
                                result = async {
                                    match request.kind {
                                        StreamKind::Listen => listeners.serve(request.session, request.stream).await,
                                        _ => paxri_core::serve(|| current.borrow().clone(), &id, request.stream).await,
                                    }
                                } => if let Err(error) = result { log::debug!("Forwarding stream: {error:#}"); }
                            }
                        });
                    }
                    _ = flows.join_next(), if !flows.is_empty() => {}
                    changed = info.changed() => {
                        if changed.is_err() { break; }
                        let Some(client) = weak.upgrade() else { break };
                        let latest = info.borrow_and_update().clone();
                        match client.update_devices(
                            |devices| {
                                let mut next = devices.clone();
                                let mut changed = false;
                                for (id, data) in &latest {
                                    if let Some(peer) = next.peers.get_mut(id) {
                                        if let Some(name) = data
                                            .device_name
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|name| !name.is_empty())
                                            && peer.name != name
                                        {
                                            peer.name = name.to_owned();
                                            changed = true;
                                        }
                                        if data.platform != paxri_config::DevicePlatform::Unknown && peer.platform != data.platform {
                                            peer.platform = data.platform;
                                            changed = true;
                                        }
                                        if peer.capabilities != Some(data.capabilities) {
                                            peer.capabilities = Some(data.capabilities);
                                            changed = true;
                                        }
                                    }
                                }
                                Ok(changed.then_some((next, ())))
                            },
                            |_, _| {},
                        ).await {
                            Ok(Some((snapshot, ()))) => {
                                updates.send(Update::Devices(snapshot)).await;
                            }
                            Ok(None) => {}
                            Err(e) => log::warn!("Saving peer device info: {e}"),
                        }
                    }
                    ticket = changes.recv() => {
                        let (Some(ticket), Some(client)) = (ticket, weak.upgrade()) else { break };
                        let id = ticket.endpoint_addr().id.to_string();
                        if let Err(e) = client.update_devices(
                            |devices| {
                                if !devices.peers.get(&id).is_some_and(|old| old.ticket != ticket) {
                                    return Ok(None);
                                }
                                let mut next = devices.clone();
                                next.peers.get_mut(&id).unwrap().ticket = ticket.clone();
                                Ok(Some((next, ())))
                            },
                            |_, _| {},
                        ).await {
                            log::warn!("Saving peer address: {e}");
                        }
                    }
                }
            }
        });
        client
            .tasks
            .lock()
            .expect("client tasks")
            .extend([watch_task, unpair_task, event_task]);
        Ok(client)
    }

    pub fn refresh_presence(&self) {
        self.transport.refresh_presence();
    }

    /// Run a single-flight round-trip health check on `connection`. Retires the connection
    /// immediately if it does not respond within [`CONNECTION_PROBE_TIMEOUT`].
    pub async fn verify_connection(
        self: &Arc<Self>,
        peer: &str,
        connection: &gateway::NativeSession,
    ) -> bool {
        let conn_id = connection.id();
        let mut rx = {
            let mut probing = self.probing.lock().expect("probing map");
            if let Some(existing) = probing.get(&conn_id) {
                existing.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                probing.insert(conn_id, rx.clone());
                let client = self.clone();
                let peer = peer.to_owned();
                let connection = connection.clone();
                tokio::spawn(async move {
                    let probe = paxri_terminal::managed::request_with_timeout(
                        connection.clone(),
                        paxri_terminal::managed::Request::List,
                        CONNECTION_PROBE_TIMEOUT,
                    )
                    .await;
                    let alive = probe.is_ok();
                    if !alive && client.transport.retire_session(&peer, &connection) {
                        log::warn!("Retiring unresponsive connection to {peer}");
                        client.transport.refresh_presence();
                    }
                    let _ = tx.send(Some(alive));
                    client.probing.lock().expect("probing map").remove(&conn_id);
                });
                rx
            }
        };
        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|value| *value)
            .unwrap_or(false)
    }

    pub async fn refresh_network(self: &Arc<Self>) {
        self.router.endpoint().network_change().await;
        self.transport.refresh_presence();
        let live = self.transport.live_sessions();
        let mut checks = tokio::task::JoinSet::new();
        for (peer, session) in live {
            let client = self.clone();
            checks.spawn(async move {
                client.verify_connection(&peer, &session).await;
            });
        }
        while checks.join_next().await.is_some() {}
    }

    pub async fn reconnect(&self, id: &str) -> Result<(Vec<PeerConnection>, PeerConnectionState)> {
        let session = self.transport.reconnect_peer(id).await?;
        let paths = self.transport.connections().remove(id).unwrap_or_default();
        let state = PeerConnectionState::Connected {
            connection_id: session.id() as u64,
        };
        Ok((paths, state))
    }

    pub fn notify_ui_attached(&self) {
        self.viewed_peer.send_modify(|_| {});
    }

    pub fn watch_peer(&self, id: Option<&str>, list_interval: Option<Duration>) {
        let page = ViewedPage {
            peer: id.map(str::to_owned),
            list_interval,
        };
        self.viewed_peer.send_if_modified(|current| {
            if *current == page {
                return false;
            }
            *current = page;
            true
        });
    }

    async fn watch_connections(
        weak: Weak<Self>,
        mut viewed: watch::Receiver<ViewedPage>,
        updates: UpdateSink,
        connection_state: impl Fn(usize, usize),
    ) {
        let Some(transport) = weak.upgrade().map(|c| c.transport.clone()) else {
            return;
        };
        let mut changes = transport.subscribe_peer_changes();
        let mut phases = transport.subscribe_phase_changes();
        let mut config = transport.subscribe_config();
        let mut times = BTreeMap::new();
        let mut foreground = crate::ACTIVITY_VISIBLE.subscribe();
        let mut last_service_state = None;
        loop {
            let latest = changes.borrow_and_update().clone();
            let _ = *phases.borrow_and_update();
            if times != latest {
                times = latest;
                let Some(client) = weak.upgrade() else { break };
                if let Err(e) = client
                    .update_devices_file(|devices| {
                        let mut dirty = false;
                        for (id, changed) in &times {
                            if let Some(peer) = devices.peers.get_mut(id)
                                && peer.last_status_change_ms.is_none_or(|old| old < *changed)
                            {
                                peer.last_status_change_ms = Some(*changed);
                                dirty = true;
                            }
                        }
                        dirty
                    })
                    .await
                {
                    log::warn!("Saving peer connection times: {e}");
                }
            }
            let visible = *foreground.borrow_and_update();
            let page = viewed.borrow_and_update().clone();
            let mut interval = Duration::from_secs(60);
            let paths = transport.connections();
            let states: BTreeMap<String, PeerConnectionState> = transport
                .connection_states()
                .into_iter()
                .map(|(id, (phase, conn_id))| (id, PeerConnectionState::from_phase(phase, conn_id)))
                .collect();
            let paired_count = paths.len();
            let connected_count = paths.values().filter(|links| !links.is_empty()).count();
            let state = (paired_count, connected_count);
            if last_service_state != Some(state) {
                connection_state(state.0, state.1);
                last_service_state = Some(state);
            }
            if visible {
                let snapshot = Presence {
                    paths,
                    states,
                    changed_at: times.clone(),
                };
                // Sample the visible connection's graphs each second. The list only needs to age its labels.
                if page.peer.as_deref().is_some_and(|id| snapshot.online(id)) {
                    interval = Duration::from_secs(1);
                }
                if let Some(list_interval) = page.list_interval { interval = list_interval; }
                updates.send(Update::Presence(snapshot)).await;
            }
            tokio::select! {
                result = changes.changed() => if result.is_err() { break; },
                result = phases.changed() => if result.is_err() { break; },
                result = config.changed() => if result.is_err() { break; },
                result = viewed.changed() => if result.is_err() { break; },
                result = foreground.changed() => if result.is_err() { break; },
                _ = tokio::time::sleep(interval), if visible => {}
            }
        }
    }

    async fn persist_devices(&self, snapshot: SavedDevices) -> Result<()> {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || write_devices_file(&file, &snapshot))
            .await
            .context("Device state writer task failed")?
    }

    /// Serializes disk writes through `devices_io` and never holds `devices` across `spawn_blocking`.
    async fn update_devices_file(
        &self,
        mutate: impl FnOnce(&mut SavedDevices) -> bool,
    ) -> Result<bool> {
        let _io = self.devices_io.lock().await;
        let next = {
            let devices = self.devices.lock().await;
            let mut next = devices.clone();
            if !mutate(&mut next) {
                return Ok(false);
            }
            next
        };
        self.persist_devices(next.clone()).await?;
        *self.devices.lock().await = next;
        Ok(true)
    }

    async fn update_devices<R>(
        &self,
        prepare: impl FnOnce(&SavedDevices) -> Result<Option<(SavedDevices, R)>>,
        on_commit: impl FnOnce(&SavedDevices, &R),
    ) -> Result<Option<(Peers, R)>> {
        let _io = self.devices_io.lock().await;
        let (next, settings, output) = {
            let devices = self.devices.lock().await;
            let Some((next, output)) = prepare(&devices)? else {
                return Ok(None);
            };
            let settings = config(&next, self.relay_url.as_deref())?;
            (next, settings, output)
        };
        self.persist_devices(next.clone()).await?;
        let mut devices = self.devices.lock().await;
        // Presence reacts to the configuration event and must see the new address immediately.
        for (id, peer) in &next.peers {
            self.transport.set_peer(id.clone(), peer.ticket.clone());
        }
        self.transport.update_config(settings);
        on_commit(&next, &output);
        let snapshot = next.peers.clone();
        *devices = next;
        Ok(Some((snapshot, output)))
    }

    pub async fn list(&self) -> Peers {
        self.devices.lock().await.peers.clone()
    }

    pub async fn pair(&self, invite: Invitation, mut cancel: oneshot::Receiver<()>) -> Result<Option<Peers>> {
        let id = invite.ticket.endpoint_addr().id.to_string();
        ensure!(id != self.transport.id(), "Choose another device’s invitation");
        {
            let devices = self.devices.lock().await;
            ensure!(!devices.peers.contains_key(&id), "Device already paired");
            ensure!(
                devices.peers.len() < paxri_config::limits::DEFAULT_MAX_PEERS,
                "Paired device limit reached ({}). Remove an existing device first.",
                paxri_config::limits::DEFAULT_MAX_PEERS
            );
        }
        let attempt = uuid::Uuid::new_v4().simple().to_string();
        let local = self
            .transport
            .contact(crate::DEVICE_NAME.borrow().effective());
        let mut pending = tokio::select! {
            biased;
            _ = &mut cancel => return Ok(None),
            result = self.transport.start_pairing(&invite, &local, &attempt) => result?,
        };
        let answer = tokio::select! {
            biased;
            _ = &mut cancel => None,
            result = timeout(Duration::from_secs(120), pending.decision()) => Some(result),
        };
        let decision = match answer {
            Some(Ok(decision)) => decision?,
            withdrawn => {
                pending.withdraw();
                // Approval may already have been written by the gateway. Revoke only this attempt.
                let notice = PendingUnpair {
                    name: format!("Device {}", paxri_config::peer_id::default_prefix(&id)),
                    ticket: invite.ticket.to_string(),
                    request_id: uuid::Uuid::new_v4().simple().to_string(),
                    pairing_id: Some(attempt),
                };
                let saved = self
                    .update_devices(
                        |devices| {
                            if devices.pending_unpairs.contains_key(&id) {
                                // Keep an older local unpair until the remote has acknowledged it.
                                return Ok(None);
                            }
                            let mut next = devices.clone();
                            next.pending_unpairs.insert(id.clone(), notice.clone());
                            Ok(Some((next, ())))
                        },
                        |_, _| {},
                    )
                    .await?;
                if saved.is_none() {
                    self.transport.notify_unpair(&id, &notice).await?;
                }
                if withdrawn.is_some() { bail!("Pairing approval timed out"); }
                return Ok(None);
            }
        };
        let peer = match decision {
            Decision::Accepted(contact) => contact,
            Decision::Rejected(reason) => bail!("{reason}"),
        };
        let id = peer.id().to_string();
        let (snapshot, ()) = self
            .update_devices(
                |devices| {
                    if !devices.peers.contains_key(&id) {
                        ensure!(
                            devices.peers.len() < paxri_config::limits::DEFAULT_MAX_PEERS,
                            "Paired device limit reached ({}). Remove an existing device first.",
                            paxri_config::limits::DEFAULT_MAX_PEERS
                        );
                    }
                    let mut next = devices.clone();
                    next.pending_unpairs.remove(&id);
                    next.peers.insert(
                        id.clone(),
                        Peer {
                            name: peer.name.clone(),
                            last_status_change_ms: Some(unix_time_ms()),
                            capabilities: Some(peer.capabilities),
                            platform: peer.platform,
                            ticket: peer.ticket.clone(),
                            generation: Some(attempt.clone()),
                        },
                    );
                    Ok(Some((next, ())))
                },
                |_, _| self.transport.remember_contact(&peer),
            )
            .await?
            .expect("accepted pairing always updates devices");
        Ok(Some(snapshot))
    }

    pub async fn unpair(&self, id: &str, generation: Option<&str>) -> Result<Peers> {
        let ack = self.remove(id, generation, true).await?;
        ensure!(matches!(ack, UnpairAck::Cleared), "The pairing changed. Open the device to try again.");
        Ok(self.list().await)
    }

    async fn remove(&self, id: &str, generation: Option<&str>, notify_peer: bool) -> Result<UnpairAck> {
        let mut rejected = false;
        let removed = self
            .update_devices(
                |devices| {
                    let Some(peer) = devices.peers.get(id) else {
                        return Ok(None);
                    };
                    if generation != peer.generation.as_deref() {
                        rejected = true;
                        return Ok(None);
                    }
                    let endpoint = peer.ticket.endpoint_addr().id;
                    let mut next = devices.clone();
                    next.peers.remove(id);
                    if notify_peer {
                        next.pending_unpairs.insert(id.to_owned(), PendingUnpair {
                            name: peer.name.clone(),
                            ticket: peer.ticket.to_string(),
                            request_id: uuid::Uuid::new_v4().simple().to_string(),
                            pairing_id: peer.generation.clone(),
                        });
                    }
                    Ok(Some((next, endpoint)))
                },
                |_, endpoint| self.transport.forget_peer(*endpoint),
            )
            .await?;
        if rejected {
            return Ok(UnpairAck::NewerPairing);
        }
        let _ = removed;
        Ok(UnpairAck::Cleared)
    }

    async fn deliver_unpairs(weak: Weak<Self>, mut config: watch::Receiver<Arc<Config>>) {
        loop {
            let pending = match config.wait_for(|cfg| !cfg.pending_unpairs.is_empty()).await {
                Ok(cfg) => cfg.pending_unpairs.clone(),
                Err(_) => return,
            };
            for (id, notice) in &pending {
                let Some(client) = weak.upgrade() else { return };
                if config.borrow().pending_unpairs.get(id) != Some(notice) { continue; }
                if client.transport.notify_unpair(id, notice).await.is_ok() {
                    if let Err(error) = client
                        .update_devices(
                            |devices| {
                                if devices.pending_unpairs.get(id) != Some(notice) {
                                    return Ok(None);
                                }
                                let mut next = devices.clone();
                                next.pending_unpairs.remove(id);
                                Ok(Some((next, ())))
                            },
                            |_, _| {},
                        )
                        .await
                    {
                        log::warn!("Saving unpair confirmation: {error}");
                    }
                }
            }
            // New notices wake immediately. An unreachable device is retried on a timer.
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(45)) => {}
                changed = config.wait_for(|cfg| cfg.pending_unpairs.iter().any(|(id, notice)| pending.get(id) != Some(notice))) => {
                    if changed.is_err() { return; }
                }
            }
        }
    }

    pub async fn manage_terminal(
        self: &Arc<Self>,
        peer: &str,
        request: paxri_terminal::managed::Request,
    ) -> Result<Vec<paxri_terminal::managed::Key>> {
        let session = self.transport.online_session(peer)?;
        let limit = match request {
            paxri_terminal::managed::Request::End(_) => ATTACH_REQUEST_TIMEOUT,
            _ => CREATE_REQUEST_TIMEOUT,
        };
        let result =
            paxri_terminal::managed::request_with_timeout(session.clone(), request, limit).await;
        if result
            .as_ref()
            .is_err_and(|e| e.is::<tokio::time::error::Elapsed>())
        {
            self.verify_connection(peer, &session).await;
        }
        result.map(|(_, keys)| keys)
    }

    pub fn spawn_terminal(
        self: Arc<Self>,
        rt: &tokio::runtime::Handle,
        peer: String,
        expected_connection_id: u64,
        action: paxri_terminal::managed::Request,
        out: Sender<Update>,
        id: AttachmentId,
        layout: HistoryLayout,
    ) -> (
        mpsc::UnboundedSender<Frame>,
        Arc<Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        use paxri_terminal::managed::{Rejected, Request};
        let (input, keys) = mpsc::unbounded_channel();
        let probe_now = Arc::new(Notify::new());
        let trigger = probe_now.clone();
        let job = rt.spawn(async move {
            let mut changes = self.transport.subscribe_peer_changes();
            let connection = match self.transport.online_session(&peer) {
                Ok(connection) if connection.id() as u64 == expected_connection_id => connection,
                Ok(_) => {
                    let _ = out.send(Update::End(id, Err(ConnectionReplaced.into()))).await;
                    return;
                }
                Err(error) => {
                    let _ = out.send(Update::End(id, Err(error))).await;
                    return;
                }
            };
            let run = async {
                if matches!(action, Request::End(_)) {
                    paxri_terminal::managed::request_with_timeout(
                        connection.clone(),
                        action,
                        ATTACH_REQUEST_TIMEOUT,
                    )
                    .await
                    .map(|_| 0)
                } else {
                    self.terminal(
                        &peer,
                        connection.clone(),
                        action,
                        keys,
                        trigger,
                        out.clone(),
                        id,
                        layout,
                    )
                    .await
                }
            };
            // A closed or replaced connection invalidates an in-flight attach or history replay immediately.
            let replaced = async {
                tokio::select! {
                    _ = connection.closed() => bail!(ConnectionReplaced),
                    result = async {
                        loop {
                            changes.changed().await?;
                            if !self.transport.online_session(&peer).is_ok_and(|s| s.same_connection(&connection)) {
                                bail!(ConnectionReplaced);
                            }
                        }
                    } => result,
                }
            };
            let mut result = tokio::select! {
                result = run => result,
                result = replaced => result,
            };
            if result
                .as_ref()
                .is_err_and(|e| e.is::<tokio::time::error::Elapsed>())
            {
                // A single stalled viewer should not tear down working port forwards.
                // Wait for the single-flight connection probe to finish before reporting End
                // so the UI never retries against a dead connection that is about to be retired.
                if !self.verify_connection(&peer, &connection).await {
                    result = Err(ConnectionReplaced.into());
                }
            }
            if let Request::Attach(key, _) | Request::End(key) = action
                && result.as_ref().is_err_and(|e| e.is::<Rejected>())
            {
                // The shell may have exited or an earlier stop may have reached the host.
                match self.manage_terminal(&peer, Request::List).await {
                    Ok(keys) if !keys.contains(&key) => {
                        let _ = out.send(Update::SessionGone(id)).await;
                        return;
                    }
                    Ok(_) => {}
                    Err(error) => result = Err(error),
                }
            }
            let _ = out.send(Update::End(id, result)).await;
        });
        (input, probe_now, job)
    }

    async fn terminal(
        self: &Arc<Self>,
        id: &str,
        session: gateway::NativeSession,
        action: paxri_terminal::managed::Request,
        input: mpsc::UnboundedReceiver<Frame>,
        probe_now: Arc<Notify>,
        out: Sender<Update>,
        attachment_id: AttachmentId,
        layout: HistoryLayout,
    ) -> Result<u32> {
        ensure!(
            self.devices
                .lock()
                .await
                .peers
                .get(id)
                .is_some_and(Peer::supports_shell),
            "This device does not host an interactive shell"
        );
        use paxri_terminal::managed::{self, AttachmentEvent, Request};
        let ready = Arc::new(Notify::new());
        // If attaching does not reach Ready quickly, start probing the shared connection
        // in parallel so a half-open connection is retired without waiting for serial timeouts.
        let _watchdog = AbortOnDrop(tokio::spawn({
            let client = self.clone();
            let peer = id.to_owned();
            let session = session.clone();
            let ready = ready.clone();
            async move {
                tokio::select! {
                    _ = ready.notified() => {}
                    _ = tokio::time::sleep(SLOW_ATTACH_PROBE_DELAY) => {
                        client.verify_connection(&peer, &session).await;
                    }
                }
            }
        }));
        let request_timeout = match action {
            Request::Create(..) => CREATE_REQUEST_TIMEOUT,
            _ => ATTACH_REQUEST_TIMEOUT,
        };
        let (mut stream, _) = managed::request_with_timeout(session, action, request_timeout).await?;
        if matches!(action, Request::Create(..)) {
            out.send(Update::HostConfirmed(attachment_id)).await?;
        }
        let history = managed::read_history_with_timeout(&mut stream, HISTORY_IDLE_TIMEOUT).await?;
        let (Request::Attach(..) | Request::Create(..)) = action else {
            bail!("Invalid interactive terminal request");
        };
        if matches!(action, Request::Attach(..)) || !history.is_empty() {
            let screen = tokio::task::spawn_blocking(move || {
                let mut screen = Emulator::with_palette(layout.size, layout.palette, layout.font);
                screen.process(&history);
                screen.finish_batch();
                screen.take_bell();
                Box::new(screen)
            }).await?;
            // Publish the restored grid before consuming live output on this attachment.
            out.send(Update::History(attachment_id, screen)).await?;
        }

        let out = &out;
        let ready_signal = &ready;
        managed::attachment_with_probe(stream, input, true, Some(probe_now), |event| async move {
            let update = match event {
                AttachmentEvent::Ready => {
                    ready_signal.notify_one();
                    Update::Connected(attachment_id)
                }
                AttachmentEvent::Output(bytes) => Update::Output(attachment_id, bytes),
            };
            out.send(update).await?;
            Ok(())
        })
        .await
    }
}
