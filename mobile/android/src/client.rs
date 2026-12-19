use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use async_channel::Sender;
use paxri_config::{Config, PendingUnpair, shell::Shell};
use paxri_core::{
    PeerSession, StreamKind,
    connection::{PeerConnection, unix_time_ms},
    tuning::gateway_queue,
};
use paxri_native::{
    gateway::{
        self, NativeTransport,
        pairing::{Decision, Incoming, Invitation, UnpairAck},
    },
};
use paxri_control::LOCAL_TERMINAL;
use paxri_terminal::{Frame, managed::{self, Request}};
use paxri_terminal_host::Registry;
use paxri_pages::sessions::lifecycle::PeerConnectionState;
use crate::profile::{self, SavedDevices};
pub use crate::profile::{Peer, Peers};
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
pub(super) const SLOW_ATTACH_PROBE_DELAY: Duration = Duration::from_secs(3);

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

#[derive(Default)]
pub struct Presence {
    pub network_log: Option<Vec<paxri_core::network_log::NetworkEvent>>,
    pub directory: Option<paxri_config::nodes::DirectoryStatus>,
    pub relays: Vec<paxri_core::connection::RelayNodeStatus>,
    pub turn_probes: paxri_core::connection::TurnProbes,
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
    attachment: u64,
    network: bool,
    peer: Option<String>,
    list_interval: Option<Duration>,
}

pub struct Client {
    terminals: Arc<Registry>,
    viewed_peer: watch::Sender<ViewedPage>,
    transport: Arc<NativeTransport>,
    device_id: String,
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    router: iroh::protocol::Router,
    mapping: Mutex<Option<gateway::LanMapping>>,
    devices_io: Mutex<()>,
    devices: Mutex<SavedDevices>,
    native: paxri_config::Native,
    limits: paxri_config::limits::Limits,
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

/// Shells that run in Paxri's own sandbox share the private home and CLI.
fn android_shell(
    shell: Shell,
    home: &Path,
    tools: Option<&paxri_embedded::ShellTools>,
) -> Result<paxri_terminal::pty::CommandBuilder> {
    std::fs::create_dir_all(home)?;
    let system = Path::new(paxri_config::shell::ANDROID_DEFAULT_SHELL);
    let selected = shell.program();
    let program = selected.as_deref().unwrap_or(system);
    let mut command = paxri_terminal::pty::CommandBuilder::new(program);
    if program.file_name().is_some_and(|name| name == "busybox") {
        command.arg("sh");
        // SHELL must work as a standalone program without an applet argument.
        command.env("SHELL", system);
    } else {
        command.env("SHELL", program);
    }
    command.cwd(home);
    command.env("HOME", home);
    command.env("TMPDIR", home);
    if let Some(tools) = tools {
        tools.configure(&mut command);
    }
    Ok(command)
}

impl Client {
    pub(crate) fn set_terminal_policy(&self, policy: &crate::gateway::GatewayPolicy) {
        self.terminals.shells.send_replace((policy.shell.clone(), policy.shell_profiles.clone()));
        self.terminals.session_keep_alive.send_replace(policy.session_keep_alive);
    }

    pub fn policy(&self) -> paxri_config::permissions::Policy {
        self.transport.subscribe_config().borrow().policy()
    }

    pub async fn set_permission(&self, change: paxri_config::permissions::Change) -> Result<paxri_config::permissions::Policy> {
        let _io = self.devices_io.lock().await;
        let file = self.file.clone();
        let mut config = tokio::task::spawn_blocking(move || paxri_config::file::set_permission(&file, &change)).await??;
        config.native = self.native.clone();
        config.gateway.limits = self.limits;
        let policy = config.policy();
        self.transport.update_config(Arc::new(profile::for_transport(config)));
        Ok(policy)
    }

    pub fn refresh_directories(&self) { self.transport.directory.refresh(); }
    pub fn set_directories(&self, urls: Option<&[paxri_config::Url]>) { self.transport.directory.configure(urls); }

    pub async fn manage_forward(
        &self,
        peer_id: &str,
        name: &str,
        action: paxri_control::PeerForward,
    ) -> Result<paxri_control::forwarding::Rules> {
        let session = self.forward_session(peer_id, &action).await?;
        paxri_control::forwarding::query(self.transport.as_ref(), name, session, action).await
    }

    async fn forward_session(
        &self, peer_id: &str, action: &paxri_control::PeerForward,
    ) -> Result<gateway::NativeSession> {
        let session = self.transport.online_session(peer_id)?;
        if action.requests_multiple_ports() {
            self.transport.require_multi_port_forwards(&session).await?;
        }
        if let Some(protocol) = action.requested_protocol() {
            self.transport.require_forward_protocol(&session, protocol).await?;
        }
        if matches!(action, paxri_control::PeerForward::Create { paused: true, .. }) {
            self.transport.require_paused_forward_creation(&session).await?;
        }
        Ok(session)
    }

    pub async fn move_forward(
        &self,
        from_id: &str,
        from_name: &str,
        rule_id: &str,
        was_local_listen: bool,
        to_id: &str,
        to_name: &str,
        create: paxri_control::PeerForward,
    ) -> Result<()> {
        let _ = self.transport.online_session(from_id)?;
        let paxri_control::PeerForward::Create { direction, paused, .. } = &create else {
            bail!("Expected forwarding rule creation");
        };
        let to_session = self.forward_session(to_id, &create).await?;
        let paused_old = paxri_pages::forwarding::needs_pause_before_move(
            !*paused,
            if was_local_listen {
                paxri_control::Direction::Local
            } else {
                paxri_control::Direction::Remote
            },
            *direction,
        );
        if paused_old {
            self.manage_forward(
                from_id,
                from_name,
                paxri_control::PeerForward::SetEnabled {
                    id: rule_id.to_owned(),
                    enabled: false,
                },
            )
            .await?;
        }
        if let Err(error) = paxri_control::forwarding::query(
            self.transport.as_ref(), to_name, to_session, create,
        ).await {
            if paused_old && let Err(restore) = self.manage_forward(
                from_id,
                from_name,
                paxri_control::PeerForward::SetEnabled { id: rule_id.to_owned(), enabled: true },
            ).await {
                return Err(error.context(format!("Could not resume the source rule on {from_name}: {restore:#}")));
            }
            return Err(error);
        }
        self.manage_forward(
            from_id,
            from_name,
            paxri_control::PeerForward::Remove {
                id: rule_id.to_owned(),
            },
        )
        .await
        .with_context(|| {
            format!(
                "Created forwarding rule on {to_name}, but could not remove the previous rule on {from_name}"
            )
        })?;
        Ok(())
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub async fn shutdown(&self) {
        self.terminals.shutdown();
        let handles = std::mem::take(&mut *self.tasks.lock().expect("client tasks"));
        for handle in &handles {
            handle.abort();
        }
        // Release the CLI listener and address lock before a gateway restart.
        for handle in handles {
            let _ = handle.await;
        }
        if let Some(mapping) = self.mapping.lock().await.take() { mapping.stop().await; }
        let _ = timeout(Duration::from_secs(3), self.router.shutdown()).await;
    }

    pub async fn start(
        dir: &Path,
        config: Config,
        updates: UpdateSink,
        connection_state: impl Fn(usize, usize) + Send + 'static,
    ) -> Result<Arc<Self>> {
        std::fs::create_dir_all(dir)?;
        let key = paxri_native::identity::init(&dir.join("device.key"))?;
        let file = dir.join(profile::CONFIG_FILE);
        let devices = SavedDevices::read(&config)?;
        let native = config.native.clone();
        let limits = config.gateway.limits;
        let (incoming, mut requests) = mpsc::channel(gateway_queue::PAIRING_REQUESTS);
        let (streams, mut unsolicited) = mpsc::channel(gateway_queue::INCOMING_STREAMS);
        let (addresses, mut changes) = mpsc::channel(gateway_queue::PEER_ADDRESSES);
        let (transport, router, mapping) = gateway::start(
            key,
            &file,
            Arc::new(profile::for_transport(config)),
            false,
            paxri_config::DeviceCapabilities {
                shell: true,
                exec: true,
                managed_terminals: true,
                shell_selection: true,
                terminal_heartbeat: true,
                terminal_forwarding: true,
                forward_rules: Some(false),
                udp_forwarding: true,
                dual_forwarding: true,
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
        let tools = crate::bridge::NATIVE_LIB_DIR.get()
            .context("Missing native library directory")
            .and_then(|native| paxri_embedded::ShellTools::install(dir, native))
            .map_err(|e| log::warn!("Installing the terminal CLI: {e:#}")).ok();
        let socket = tools.as_ref().map(|t| t.socket.clone());
        let home = dir.join("home");
        let mut terminals = Registry::new(
            transport.clone(),
            Arc::new(tokio::sync::Semaphore::new(limits.max_terminal_sessions)),
            Config::allows_android_shell,
            move |_, _, shell| {
                let command = android_shell(shell, &home, tools.as_ref());
                async move { command }
            },
        );
        terminals.termux = Some(crate::bridge::launch_termux);
        let client = Arc::new(Self {
            terminals: Arc::new(terminals),
            viewed_peer,
            transport,
            device_id,
            tasks: std::sync::Mutex::new(vec![presence]),
            router,
            mapping: Mutex::new(mapping),
            devices_io: Mutex::new(()),
            devices: Mutex::new(devices),
            native,
            limits,
            file,
        });
        if let Some(path) = socket {
            match paxri_embedded::listen(&path, client.transport.clone(), client.terminals.clone(),
                || crate::DEVICE_NAME.borrow().effective()).await {
                Ok(task) => client.tasks.lock().expect("client tasks").push(task),
                Err(e) => log::warn!("Starting the terminal CLI socket: {e:#}"),
            }
        }
        let watch_task = tokio::spawn(Self::watch_connections(
            Arc::downgrade(&client),
            viewed,
            updates.clone(),
            connection_state,
        ));
        let weak = Arc::downgrade(&client);
        let unpair_task = tokio::spawn(gateway::unpair::retry_pending(
            client.transport.subscribe_config(),
            move |id, notice, expires| {
                let client = weak.upgrade();
                async move {
                    if let Some(client) = client {
                        client.deliver_unpair(&id, &notice, expires).await;
                    }
                }
            },
        ));
        let weak = Arc::downgrade(&client);
        let event_task = tokio::spawn(async move {
            let mut flows = tokio::task::JoinSet::new();
            let slots = Arc::new(tokio::sync::Semaphore::new(
                limits.max_concurrent_streams,
            ));
            let Some(client) = weak.upgrade() else { return };
            let terminals = client.terminals.clone();
            let config = client.transport.subscribe_config();
            let listeners = Arc::new(paxri_core::reverse::Listeners::with_limit(
                config.clone(),
                slots.clone(),
                limits.max_reverse_listeners,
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
                        if !matches!(request.kind, StreamKind::Services | StreamKind::Listen | StreamKind::ManagedTerminal | StreamKind::Command | StreamKind::Pipe) || !config.borrow().is_paired(&id) { continue; }
                        let Ok(permit) = slots.clone().try_acquire_owned() else { continue };
                        let mut cfg = config.clone();
                        let listeners = listeners.clone();
                        let terminals = terminals.clone();
                        let stream_slots = slots.clone();
                        flows.spawn(async move {
                            let _permit = permit;
                            let current = cfg.clone();
                            tokio::select! {
                                biased;
                                _ = cfg.wait_for(|c| !c.is_paired(&id)) => {}
                                result = async {
                                    match request.kind {
                                        StreamKind::ManagedTerminal => terminals.remote(request.session, stream_slots, request.stream).await,
                                        StreamKind::Command | StreamKind::Pipe => terminals.command(&id, request.kind, request.stream).await,
                                        StreamKind::Listen => listeners.serve(request.session, request.stream).await,
                                        _ => paxri_core::serve(current, &id, request.stream).await,
                                    }
                                } => if let Err(error) = result { log::debug!("Incoming stream: {error:#}"); }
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

    async fn verify_connection(&self, connection: &gateway::NativeSession) -> bool {
        let mut rx = self.transport.start_connection_probe(connection);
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
        for (_, session) in live {
            let client = self.clone();
            checks.spawn(async move {
                client.verify_connection(&session).await;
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

    pub fn live_connection_id(&self, peer: &str) -> Option<u64> {
        if peer == LOCAL_TERMINAL { return Some(1); }
        self.transport.online_session(peer).ok().map(|s| s.id() as u64)
    }

    pub fn notify_ui_attached(&self) {
        self.viewed_peer.send_modify(|page| page.attachment = page.attachment.wrapping_add(1));
    }

    pub fn watch_peer(&self, id: Option<&str>, list_interval: Option<Duration>, network: bool) {
        self.viewed_peer.send_if_modified(|current| {
            let page = ViewedPage {
                attachment: current.attachment,
                network,
                peer: id.map(str::to_owned),
                list_interval,
            };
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
        let mut journal = transport.network_log();
        let mut log_cursor = 0;
        let mut attachment = 0;
        let mut changes = transport.subscribe_peer_changes();
        let mut relays = transport.subscribe_relays();
        let mut turn_probes = transport.subscribe_turn_probes();
        let mut directory = transport.directory.subscribe();
        let mut phases = transport.subscribe_phase_changes();
        let mut config = transport.subscribe_config();
        let mut times = BTreeMap::new();
        let mut foreground = crate::ACTIVITY_VISIBLE.subscribe();
        let mut last_service_state = None;
        loop {
            let catalog = directory.borrow_and_update().clone();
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
            if page.attachment != attachment {
                attachment = page.attachment;
                log_cursor = 0;
            }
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
                let network_log = if page.network || page.peer.is_some() {
                    let rows = journal.borrow_and_update();
                    let events = paxri_core::network_log::after(&rows, log_cursor);
                    if let Some(last) = events.last() { log_cursor = last.seq; }
                    (!events.is_empty()).then_some(events)
                } else { None };
                let snapshot = Presence {
                    network_log,
                    relays: relays.borrow_and_update().clone(),
                    turn_probes: turn_probes.borrow_and_update().clone(),
                    directory: Some(catalog),
                    paths,
                    states,
                    changed_at: times.clone(),
                };
                // Sample the visible connection's graphs each second. The list only needs to age its labels.
                if page.peer.as_deref().is_some_and(|id| snapshot.online(id)) {
                    interval = paxri_pages::connections::PEER_SAMPLE_INTERVAL;
                }
                if let Some(list_interval) = page.list_interval { interval = list_interval; }
                updates.send(Update::Presence(snapshot)).await;
            }
            tokio::select! {
                result = journal.changed(), if visible && (page.network || page.peer.is_some()) => if result.is_err() { break; },
                result = changes.changed() => if result.is_err() { break; },
                result = relays.changed() => if result.is_err() { break; },
                result = turn_probes.changed() => if result.is_err() { break; },
                result = directory.changed() => if result.is_err() { break; },
                result = phases.changed() => if result.is_err() { break; },
                result = config.changed() => if result.is_err() { break; },
                result = viewed.changed() => if result.is_err() { break; },
                result = foreground.changed() => if result.is_err() { break; },
                _ = tokio::time::sleep(interval), if visible => {}
            }
        }
    }

    async fn persist_devices(&self, previous: SavedDevices, next: SavedDevices) -> Result<Config> {
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || profile::save(&file, &previous, &next))
            .await
            .context("Device state writer task failed")?
    }

    /// Serializes disk writes through `devices_io` and never holds `devices` across `spawn_blocking`.
    async fn update_devices_file(
        &self,
        mutate: impl FnOnce(&mut SavedDevices) -> bool,
    ) -> Result<bool> {
        let _io = self.devices_io.lock().await;
        let (previous, next) = {
            let devices = self.devices.lock().await;
            let mut next = devices.clone();
            if !mutate(&mut next) {
                return Ok(false);
            }
            (devices.clone(), next)
        };
        self.persist_devices(previous, next.clone()).await?;
        *self.devices.lock().await = next;
        Ok(true)
    }

    async fn update_devices<R>(
        &self,
        prepare: impl FnOnce(&SavedDevices) -> Result<Option<(SavedDevices, R)>>,
        on_commit: impl FnOnce(&SavedDevices, &R),
    ) -> Result<Option<(Peers, R)>> {
        let _io = self.devices_io.lock().await;
        let (previous, next, output) = {
            let devices = self.devices.lock().await;
            let Some((next, output)) = prepare(&devices)? else {
                return Ok(None);
            };
            (devices.clone(), next, output)
        };
        let mut config = self.persist_devices(previous, next.clone()).await?;
        config.native = self.native.clone();
        config.gateway.limits = self.limits;
        let mut devices = self.devices.lock().await;
        // Presence reacts to the configuration event and must see the new address immediately.
        for (id, peer) in &next.peers {
            if devices.peers.get(id).is_none_or(|old| old.ticket != peer.ticket) {
                self.transport.set_peer(id.clone(), peer.ticket.clone());
            }
        }
        self.transport.update_config(Arc::new(profile::for_transport(config)));
        on_commit(&next, &output);
        let snapshot = next.peers.clone();
        *devices = next;
        Ok(Some((snapshot, output)))
    }

    pub async fn list(&self) -> Peers {
        self.devices.lock().await.peers.clone()
    }

    pub async fn pair(&self, invite: Invitation, cancel: oneshot::Receiver<()>) -> Result<Option<Peers>> {
        let id = invite.ticket.endpoint_addr().id.to_string();
        ensure!(id != self.transport.id(), "Choose another device’s invitation");
        {
            let devices = self.devices.lock().await;
            ensure!(!devices.peers.contains_key(&id), "Device already paired");
            ensure!(
                devices.peers.len() < self.limits.max_peers,
                "Paired device limit reached ({}). Remove an existing device first.",
                self.limits.max_peers
            );
        }
        let attempt = uuid::Uuid::new_v4().simple().to_string();
        let mut local = self.transport.contact(crate::DEVICE_NAME.borrow().effective());
        // The per-device capability is published after admission.
        local.capabilities.shell = false;
        local.capabilities.exec = false;
        local.capabilities.managed_terminals = false;
        local.capabilities.shell_selection = false;
        local.capabilities.terminal_heartbeat = false;
        self.transport.join_pairing(&invite, &local, &attempt, cancel,
            async |peer| {
                let (snapshot, ()) = self.update_devices(
                    |devices| {
                        if !devices.peers.contains_key(&id) {
                            ensure!(
                                devices.peers.len() < self.limits.max_peers,
                                "Paired device limit reached ({}). Remove an existing device first.",
                                self.limits.max_peers
                            );
                        }
                        let mut next = devices.clone();
                        next.pending_unpairs.remove(&id);
                        next.peers.insert(id.clone(), Peer {
                            name: peer.name.clone(),
                            last_status_change_ms: Some(unix_time_ms()),
                            capabilities: Some(peer.capabilities),
                            platform: peer.platform,
                            ticket: peer.ticket.clone(),
                            generation: Some(attempt.clone()),
                            conflicting_generations: false,
                        });
                        Ok(Some((next, ())))
                    },
                    |_, _| self.transport.remember_contact(&peer),
                ).await?.expect("accepted pairing always updates devices");
                Ok(snapshot)
            },
            async |notice| {
                let queued = self.update_devices(
                    |devices| {
                        if devices.peers.contains_key(&id) || devices.pending_unpairs.contains_key(&id) {
                            return Ok(None);
                        }
                        let mut next = devices.clone();
                        next.pending_unpairs.insert(id.clone(), notice);
                        Ok(Some((next, ())))
                    },
                    |_, _| {},
                ).await?;
                Ok(queued.is_some())
            },
        ).await
    }

    pub async fn unpair(&self, id: &str, generation: Option<&str>) -> Result<Peers> {
        let ack = self.remove(id, generation, true).await?;
        ensure!(matches!(ack, UnpairAck::Cleared), "The pairing changed. Open the device to try again.");
        Ok(self.list().await)
    }

    async fn remove(&self, id: &str, generation: Option<&str>, notify_peer: bool) -> Result<UnpairAck> {
        let mut rejected = false;
        self
            .update_devices(
                |devices| {
                    let Some(peer) = devices.peers.get(id) else {
                        return Ok(None);
                    };
                    if !peer.can_unpair(generation, notify_peer) {
                        rejected = true;
                        return Ok(None);
                    }
                    let endpoint = peer.ticket.endpoint_addr().id;
                    let mut next = devices.clone();
                    next.peers.remove(id);
                    if notify_peer {
                        next.pending_unpairs.insert(id.to_owned(), PendingUnpair {
                            name: peer.name.clone(),
                            ticket: self.transport.peer_ticket(id)?.to_string(),
                            request_id: uuid::Uuid::new_v4().simple().to_string(),
                            pairing_id: peer.generation.clone(),
                            expires_at_ms: gateway::unpair::new_deadline_ms(),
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
        Ok(UnpairAck::Cleared)
    }

    async fn deliver_unpair(&self, id: &str, notice: &PendingUnpair, expires: tokio::time::Instant) {
        let Ok(Some(delivery)) = self.transport.deliver_pending_unpair(id, notice, expires).await else {
            return;
        };
        let saved = self.update_devices(
            |devices| {
                if !delivery.can_clear(notice, devices.pending_unpairs.get(id), devices.peers.contains_key(id)) {
                    return Ok(None);
                }
                let mut next = devices.clone();
                next.pending_unpairs.remove(id);
                Ok(Some((next, ())))
            },
            |_, _| {},
        ).await;
        if let Err(error) = saved {
            log::warn!("Saving unpair confirmation: {error:#}");
        }
    }

    pub async fn manage_terminal(
        self: &Arc<Self>,
        peer: &str,
        request: paxri_terminal::managed::Request,
    ) -> Result<Vec<paxri_terminal::managed::Key>> {
        if peer == LOCAL_TERMINAL {
            return self.terminals.local(request).await.map(|(_, keys)| keys);
        }
        if matches!(request, paxri_terminal::managed::Request::List) {
            return paxri_terminal::managed::list(self.transport.as_ref(), peer).await;
        }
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
            self.verify_connection(&session).await;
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
        use managed::Rejected;
        let (input, keys) = mpsc::unbounded_channel();
        let probe_now = Arc::new(Notify::new());
        let trigger = probe_now.clone();
        let job = rt.spawn(async move {
            let mut result = if peer == LOCAL_TERMINAL {
                match self.terminals.local(action.clone()).await {
                    Ok(_) if matches!(action, Request::End(_)) => Ok(0),
                    Ok((stream, _)) => Self::attach(
                        stream, action.clone(), keys, trigger, out.clone(), id, layout, Arc::new(Notify::new()),
                    ).await,
                    Err(error) => Err(error),
                }
            } else {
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
                            action.clone(),
                            ATTACH_REQUEST_TIMEOUT,
                        )
                        .await
                        .map(|_| 0)
                    } else {
                        self.terminal(
                            &peer,
                            connection.clone(),
                            action.clone(),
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
                    if !self.verify_connection(&connection).await {
                        result = Err(ConnectionReplaced.into());
                    }
                }
                result
            };
            if matches!(action, Request::Attach(..))
                && let Err(error) = &result
                && let Some(rejected) = error.downcast_ref::<Rejected>()
                && rejected.to_string() == paxri_terminal::managed::SESSION_ENDED
            {
                let _ = out.send(Update::SessionGone(id)).await;
                return;
            }
            if let Request::End(key) = action
                && result.as_ref().is_err_and(|e| e.is::<Rejected>())
            {
                // An earlier stop may have reached the host before its reply was lost.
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

        let ready = Arc::new(Notify::new());
        // If attaching does not reach Ready quickly, start probing the shared connection
        // in parallel so a half-open connection is retired without waiting for serial timeouts.
        let _watchdog = AbortOnDrop(tokio::spawn({
            let client = self.clone();
            let session = session.clone();
            let ready = ready.clone();
            async move {
                tokio::select! {
                    _ = ready.notified() => {}
                    _ = tokio::time::sleep(SLOW_ATTACH_PROBE_DELAY) => {
                        client.verify_connection(&session).await;
                    }
                }
            }
        }));
        let request_timeout = match action {
            Request::Create(..) => CREATE_REQUEST_TIMEOUT,
            _ => ATTACH_REQUEST_TIMEOUT,
        };
        let (stream, _) = managed::request_with_timeout(session, action.clone(), request_timeout).await?;
        Self::attach(stream, action, input, probe_now, out, attachment_id, layout, ready).await
    }

    async fn attach(
        mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        action: Request,
        input: mpsc::UnboundedReceiver<Frame>,
        probe_now: Arc<Notify>,
        out: Sender<Update>,
        attachment_id: AttachmentId,
        layout: HistoryLayout,
        ready: Arc<Notify>,
    ) -> Result<u32> {
        use managed::AttachmentEvent;
        if matches!(action, Request::Create(..)) {
            out.send(Update::HostConfirmed(attachment_id)).await?;
        }
        let history = managed::read_history(&mut stream).await?;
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
