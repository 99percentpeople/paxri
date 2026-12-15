use std::{collections::BTreeMap, path::PathBuf, sync::{Arc, Weak}};

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};
use paxri_config::{Config, Direction, Forward, startup::IpcTransport};
use paxri_core::{reverse::PortListeners, tuning::gateway_queue};
mod account;
mod pairing;
mod probe;
mod temporary;
mod forward_management;
mod forward_listener;
use forward_listener::LocalListener;
mod platforms;
mod settings;
use settings::SettingsFile;
use paxri_control::{Command, ControlStream, ForwardStatus, PeerStatus, Status};
use paxri_native::gateway::NativeTransport;
mod reverse;
mod streams;
mod terminal;
mod unpair;
use reverse::{BindingState, RemoteForward, Routes};
const STREAM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Subcommand)]
enum GatewayCommand {
    /// Test an authenticated native connection in the foreground
    Probe {
        #[command(subcommand)]
        command: paxri_args::ProbeCommand<paxri_native::EndpointTicket>,
    },
}

#[derive(Parser, Clone)]
#[command(version, about = "Run the resident paxri gateway")]
struct Options {
    /// Node configuration TOML
    #[arg(long)]
    config: PathBuf,
    /// Existing private key created with paxri identity
    #[arg(long)]
    key: PathBuf,
    /// Shared IPC address (Unix socket or FIFO directory, Windows local pipe name)
    #[arg(long, global = true)]
    ipc: Option<PathBuf>,
    /// Override the profile's resident IPC transport (socket or fifo)
    #[arg(long, conflicts_with_all = ["fifo", "no_ipc"])]
    ipc_transport: Option<IpcTransport>,
    /// Connect to a launcher's private FIFO directory (Windows: local named pipe)
    #[arg(long, conflicts_with_all = ["ipc", "no_ipc"], value_name = "PATH")]
    fifo: Option<PathBuf>,
    /// Serve preconfigured peers without a local management socket or named pipe
    #[arg(long, conflicts_with_all = ["ipc", "user_managed"])]
    no_ipc: bool,
    /// Allow this background gateway to be managed by the desktop and CLI
    #[arg(long)]
    user_managed: bool,
    #[cfg(unix)]
    /// Non-root UID for shells and commands when running the gateway as root
    #[arg(long)]
    shell_uid: Option<u32>,
    /// Disable relay and public address discovery
    #[arg(long)]
    no_relay: bool,
    #[cfg(windows)]
    /// Run under the Windows Service Control Manager
    #[arg(long, conflicts_with = "fifo")]
    windows_service: bool,
}

enum Listener {
    Local(LocalListener),
    Remote(RemoteForward),
    Blocked,
    Failed(String),
}

impl Listener {
    fn state(&self) -> BindingState {
        match self {
            Self::Local(l) => BindingState {
                address: Some(l.address),
                error: None,
            },
            Self::Remote(r) => r.state(),
            Self::Blocked => BindingState {
                address: None,
                error: Some("Port forwarding denied for this device".into()),
            },
            Self::Failed(error) => BindingState {
                address: None,
                error: Some(error.clone()),
            },
        }
    }
    async fn stop(self) {
        match self {
            Self::Local(l) => l.stop().await,
            Self::Remote(r) => r.stop().await,
            Self::Failed(_) | Self::Blocked => {}
        }
    }
    fn update_destination(&self, rule: &Forward) {
        match self {
            Self::Local(l) => l.update_destination(rule),
            Self::Remote(r) => r.set_target(rule.target.clone()),
            Self::Failed(_) | Self::Blocked => {}
        }
    }
}

// The GUI's status and network monitors consume the normal stream budget. Pin their
// permits across the reservation so a closing monitor cannot make room for a transfer.
#[derive(Default)]
struct Monitors(Vec<Weak<OwnedSemaphorePermit>>);

impl Monitors {
    fn subscribe(&mut self, streams: Arc<Semaphore>) -> Option<Arc<OwnedSemaphorePermit>> {
        let permit = Arc::new(streams.try_acquire_owned().ok()?);
        self.0.retain(|watch| watch.strong_count() > 0);
        self.0.push(Arc::downgrade(&permit));
        Some(permit)
    }
}

// Reserve both pools before closing either. A failed attempt leaves admission unchanged.
fn reserve_idle(outbound: &Semaphore, inbound: &Semaphore, limit: u32, monitors: &Monitors) -> bool {
    let watching: Vec<_> = monitors.0.iter().filter_map(Weak::upgrade).collect();
    let Ok(_outgoing) = outbound.try_acquire_many(limit - watching.len() as u32) else { return false };
    let Ok(_incoming) = inbound.try_acquire_many(limit) else { return false };
    outbound.close();
    inbound.close();
    true
}

#[test]
fn update_waits_for_incoming_and_outgoing_work() {
    let (a, b) = (Arc::new(Semaphore::new(3)), Semaphore::new(3));
    let mut monitors = Monitors::default();
    let _presence = monitors.subscribe(a.clone()).unwrap();
    let _log = monitors.subscribe(a.clone()).unwrap();
    for active in [a.as_ref(), &b] {
        let _stream = active.try_acquire().unwrap();
        assert!(!reserve_idle(&a, &b, 3, &monitors));
        assert!(!a.is_closed() && !b.is_closed());
    }
    assert!(reserve_idle(&a, &b, 3, &monitors));
    assert!(a.try_acquire().is_err() && b.try_acquire().is_err());
}

struct Gateway {
    desktops: tokio::sync::watch::Sender<temporary::Lifetime>,
    active_native: paxri_config::Native,
    ipc_transport: Option<IpcTransport>,
    user_managed: bool,
    pairing: pairing::Pairings,
    config: Arc<Config>,
    config_io: Arc<Mutex<()>>,
    file: SettingsFile,
    direct_only: bool,
    transport: Arc<NativeTransport>,
    managed: Arc<paxri_terminal_host::Registry>,
    peer_changes: tokio::sync::watch::Receiver<BTreeMap<String, i64>>,
    device_info: tokio::sync::watch::Receiver<paxri_native::gateway::PeerDeviceInfo>,
    listeners: BTreeMap<String, Listener>,
    reverse_routes: Routes,
    streams: Arc<Semaphore>,
    incoming_streams: Arc<Semaphore>,
    monitors: Monitors,
    terminal_slots: Arc<Semaphore>,
}

async fn lock_config_io(gateway: &Mutex<Gateway>) -> tokio::sync::OwnedMutexGuard<()> {
    let io = gateway.lock().await.config_io.clone();
    io.lock_owned().await
}

fn effective_device_name(config: &Config) -> String {
    config
        .device_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned())
}

impl Gateway {
    fn new(transport: NativeTransport, tools: terminal::SessionTools, file: SettingsFile, config: Arc<Config>, direct_only: bool, user_managed: bool, ipc_transport: Option<IpcTransport>) -> Self {
        transport.set_device_name(effective_device_name(&config));
        let transport = Arc::new(transport);
        let terminal_slots = Arc::new(Semaphore::new(config.gateway.limits.max_terminal_sessions));
        let managed = Arc::new(paxri_terminal_host::Registry::new(
            transport.clone(), terminal_slots.clone(), Config::allows_commands,
            move |id, forwarding, shell| terminal::managed_shell(tools.clone(), id, forwarding, shell),
        ));
        Self {
            desktops: tokio::sync::watch::channel(temporary::Lifetime::new(config.gateway.startup)).0,
            active_native: config.native.clone(), ipc_transport, user_managed, pairing: Default::default(),
            config_io: Arc::new(Mutex::new(())), file, direct_only,
            managed,
            peer_changes: transport.subscribe_peer_changes(), device_info: transport.subscribe_device_info(),
            transport, listeners: BTreeMap::new(), reverse_routes: Routes::default(),
            terminal_slots,
            monitors: Monitors::default(),
            incoming_streams: Arc::new(Semaphore::new(config.gateway.limits.max_concurrent_streams)),
            streams: Arc::new(Semaphore::new(config.gateway.limits.max_concurrent_streams)), config,
        }
    }

    fn resolve_peer(&self, selector: &str) -> Result<(&String, &paxri_config::Peer)> {
        self.config.resolve_peer_with_info(selector, &self.device_info.borrow())
    }

    fn canonicalize_peer(&self, selector: &mut String) -> Result<()> {
        let (name, _) = self.resolve_peer(selector)?;
        if name != selector {
            selector.clone_from(name);
        }
        Ok(())
    }

    fn device_info_for(&self, peer: &paxri_config::Peer) -> Option<paxri_config::DeviceInfo> {
        self.device_info.borrow().get(&peer.endpoint_id.to_ascii_lowercase()).cloned()
    }

    fn forward_protocol_error(&self, rule: &Forward, peer: &paxri_config::Peer) -> Option<String> {
        let caps = self.device_info_for(peer)?.capabilities;
        let protocol = rule.peer_protocol();
        (!protocol.supported_by(caps.udp_forwarding, caps.dual_forwarding))
            .then(|| format!("{} does not support {} forwarding", rule.peer, protocol.label()))
    }

    fn peer_device_name(&self, peer: &paxri_config::Peer) -> Option<String> {
        self.device_info_for(peer).and_then(|info| info.device_name)
            .or_else(|| peer.device_name.clone())
    }

    fn peer_platform(&self, peer: &paxri_config::Peer) -> Option<paxri_config::DevicePlatform> {
        self.device_info_for(peer).map(|i| i.platform)
            .filter(|p| *p != paxri_config::DevicePlatform::Unknown)
            .or(peer.platform)
    }

    fn peer_status(&self, selector: &str) -> Result<PeerStatus> {
        let (name, peer) = self.resolve_peer(selector)?;
        let session = self.transport.online_session(name).ok();
        let phase = self.transport.connection_phase(name);
        Ok(PeerStatus {
            peer: name.clone(),
            device_name: self.peer_device_name(peer),
            device_id: peer.endpoint_id.clone(),
            platform: self.peer_platform(peer).unwrap_or_default(),
            capabilities: self.device_info_for(peer).map(|i| i.capabilities),
            state: phase.label(true).into(),
            phase,
            connections: Some(session.map(|s| s.connection_statuses()).unwrap_or_default()),
        })
    }

    fn apply_config(&mut self, config: Config) {
        self.config = Arc::new(config);
        self.transport.set_device_name(effective_device_name(&self.config));
        self.transport.update_config(self.config.clone());
    }

    fn check_forward_access(&self, alias: &str, id: &str) -> Result<()> {
        anyhow::ensure!(self.config.peers.get(alias).is_some_and(|p| p.endpoint_id.eq_ignore_ascii_case(id))
            && self.config.allows_forwarding(id), "Port forwarding denied for this device");
        Ok(())
    }

    fn check_forward_peer(&self, name: &str, expected: Option<&str>) -> Result<()> {
        if let Some(peer) = expected {
            anyhow::ensure!(
                self.config
                    .forwards
                    .get(name)
                    .is_some_and(|f| f.peer == peer),
                "Forward {name} no longer belongs to {peer}"
            );
        }
        Ok(())
    }

    pub(crate) async fn persist_file(path: PathBuf, base: String, next: String) -> Result<String> {
        tokio::task::spawn_blocking(move || paxri_config::file::save_gateway(&path, &base, next))
            .await
            .context("config persistence task panicked")?
    }

    /// Serialize a profile mutation on `config_io` and run blocking file I/O on Tokio's
    /// blocking pool while keeping `gateway` unlocked.
    pub(crate) async fn update_config<T, R>(
        gateway: &Mutex<Self>,
        prepare: impl FnOnce(&mut Self) -> Result<Option<(String, Config, T)>>,
        commit: impl FnOnce(&mut Self, T) -> R,
    ) -> Result<Option<R>> {
        let _io = lock_config_io(gateway).await;
        let prepared = {
            let mut g = gateway.lock().await;
            let Some((next, config, payload)) = prepare(&mut g)? else {
                return Ok(None);
            };
            (g.file.path.clone(), g.file.text.clone(), next, config, payload)
        };
        let (path, base, next, config, payload) = prepared;
        let saved = Self::persist_file(path, base, next).await?;
        let mut g = gateway.lock().await;
        g.file.text = saved;
        g.apply_config(config);
        Ok(Some(commit(&mut g, payload)))
    }

    async fn set_forward(
        gateway: &Mutex<Self>,
        name: &str,
        enabled: bool,
        expected_peer: Option<&str>,
        requester: Option<&str>,
    ) -> Result<()> {
        let _io = lock_config_io(gateway).await;
        Self::set_forward_locked(gateway, name, enabled, expected_peer, requester).await
    }

    async fn set_forward_locked(
        gateway: &Mutex<Self>,
        name: &str,
        enabled: bool,
        expected_peer: Option<&str>,
        requester: Option<&str>,
    ) -> Result<()> {
        enum Plan {
            Noop,
            Stop(Listener),
            BindLocal(Forward),
            StartRemote(Forward),
        }
        let plan = {
            let mut g = gateway.lock().await;
            g.check_forward_peer(name, expected_peer)?;
            let rule = g
                .config
                .forwards
                .get(name)
                .with_context(|| format!("unknown forward {name}"))?
                .clone();
            if let Some(id) = requester {
                g.check_forward_access(&rule.peer, id)?;
            }
            if enabled {
                if !g.config.allows_forwarding(&g.config.peers[&rule.peer].endpoint_id) {
                    g.listeners.insert(name.to_owned(), Listener::Blocked);
                    return Ok(());
                }
                if g.listeners
                    .get(name)
                    .is_some_and(|listener| !matches!(listener, Listener::Failed(_) | Listener::Blocked))
                {
                    Plan::Noop
                } else if rule.direction == Direction::Local {
                    Plan::BindLocal(rule)
                } else {
                    Plan::StartRemote(rule)
                }
            } else if let Some(listener) = g.listeners.remove(name) {
                Plan::Stop(listener)
            } else {
                Plan::Noop
            }
        };
        match plan {
            Plan::Noop => Ok(()),
            Plan::Stop(listener) => {
                listener.stop().await;
                Ok(())
            }
            Plan::BindLocal(rule) => {
                let socket = Self::bind(name, &rule).await?;
                let mut g = gateway.lock().await;
                if g.config.forwards.get(name) == Some(&rule)
                    && !g
                        .listeners
                        .get(name)
                        .is_some_and(|listener| !matches!(listener, Listener::Failed(_) | Listener::Blocked))
                {
                    let listener = g.start_listener(socket, &rule);
                    g.listeners.insert(name.to_owned(), listener);
                }
                Ok(())
            }
            Plan::StartRemote(rule) => {
                let mut g = gateway.lock().await;
                if g.config.forwards.get(name) == Some(&rule)
                    && !g
                        .listeners
                        .get(name)
                        .is_some_and(|listener| !matches!(listener, Listener::Failed(_) | Listener::Blocked))
                {
                    let listener = g.remote_listener(&rule);
                    g.listeners.insert(name.to_owned(), listener);
                }
                Ok(())
            }
        }
    }

    async fn bind(name: &str, rule: &Forward) -> Result<PortListeners> {
        let socket = PortListeners::bind(rule.listen, rule.protocol().sockets())
            .await
            .with_context(|| format!("bind forward {name} at {}", rule.listen))?;
        Ok(socket)
    }

    fn remote_listener(&self, rule: &Forward) -> Listener {
        Listener::Remote(RemoteForward::start(
            self.transport.clone(),
            rule.peer.clone(),
            rule.listen,
            rule.protocol(),
            rule.target.clone(),
            self.reverse_routes.clone(),
        ))
    }

    fn start_listener(&self, sockets: PortListeners, rule: &Forward) -> Listener {
        let mut local = LocalListener::new(sockets.address, rule);
        local.add_sockets(sockets, &self.transport, &self.streams);
        Listener::Local(local)
    }

    fn generate_forward_id(&self) -> Result<String> {
        loop {
            let mut bytes = [0u8; 4];
            getrandom::fill(&mut bytes)
                .map_err(|e| anyhow::anyhow!("Generate forwarding rule ID: {e}"))?;
            let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            if !self.config.forwards.contains_key(&id) {
                return Ok(id);
            }
        }
    }

    async fn change_settings(gateway: &Mutex<Self>, change: Command) -> Result<()> {
        Self::change_settings_inner(gateway, change, None).await
    }

    async fn change_settings_inner(
        gateway: &Mutex<Self>,
        change: Command,
        requester: Option<&str>,
    ) -> Result<()> {
        let paused = matches!(change, Command::CreatePausedForward { .. });
        let mut change = match change {
            Command::CreatePausedForward { rule } => Command::create_forward(rule, false),
            other => other,
        };
        let _io = lock_config_io(gateway).await;
        let (path, base_text, next_text, config, replace, bind_plan) = {
            let g = gateway.lock().await;
            // Store the configured alias while holding the same lock as the settings write.
            if let Command::SaveForward {
                rule: Forward { peer, .. },
                ..
            } = &mut change
            {
                g.canonicalize_peer(peer)?;
            }
            if let Command::SaveForward {
                id,
                expected_peer,
                ..
            }
            | Command::RemoveForward {
                id,
                expected_peer,
            } = &change
            {
                g.check_forward_peer(id, expected_peer.as_deref())?;
            }
            if let Some(id) = requester {
                let alias = match &change {
                    Command::SaveForward { rule, .. } => &rule.peer,
                    Command::RemoveForward { expected_peer: Some(peer), .. } => peer,
                    _ => anyhow::bail!("Invalid peer request"),
                };
                g.check_forward_access(alias, id)?;
            }
            if let Some(endpoint_id) = requester
                && let Command::SaveForward {
                    edit: false,
                    ..
                } = &change
            {
                let limit = g.config.gateway.limits.effective_max_forwards_per_peer();
                let count =
                    forward_management::peer_forward_count(&g.config, endpoint_id);
                anyhow::ensure!(
                    count < limit,
                    "Forwarding rule limit for this device reached ({limit}). Remove an existing rule first."
                );
            }
            if let Command::SaveForward {
                id,
                edit: false,
                ..
            } = &mut change
                && id.is_empty()
            {
                *id = g.generate_forward_id()?;
            }
            let (text, config) = g.file.prepare(&change)?;
            let mut replace = false;
            let mut bind_plan = None;
            if let Command::SaveForward { id, edit, .. } = &change {
                let rule = &config.forwards[id];
                anyhow::ensure!(config.allows_forwarding(&config.peers[&rule.peer].endpoint_id),
                    "Port forwarding denied for this device");
                if let Some(error) = g.forward_protocol_error(rule, &config.peers[&rule.peer]) {
                    anyhow::bail!("{error}");
                }
                anyhow::ensure!(
                    !g.direct_only || config.peers[&rule.peer].ticket.is_some(),
                    "direct-only forwarding to {} requires a peer ticket",
                    rule.peer
                );
                replace = (!edit && !paused)
                    || g.listeners.get(id).is_some_and(|old| {
                        if matches!(old, Listener::Failed(_) | Listener::Blocked) {
                            return true;
                        }
                        let prior = &g.config.forwards[id];
                        prior.protocol() != rule.protocol() || prior.direction != rule.direction
                            || match rule.direction {
                                Direction::Remote => {
                                    prior.peer != rule.peer || prior.listen != rule.listen
                                }
                                Direction::Local => {
                                    prior.listen != rule.listen
                                        && old.state().address != Some(rule.listen)
                                }
                            }
                    });
                if replace && rule.direction == Direction::Local {
                    let reusable = match g.listeners.get(id) {
                        Some(Listener::Local(old)) if old.address == rule.listen || g.config.forwards[id].listen == rule.listen => {
                            Some((old.address, g.config.forwards[id].protocol()))
                        }
                        _ => None,
                    };
                    bind_plan = Some((id.clone(), *edit, rule.clone(), reusable));
                }
            }
            (
                g.file.path.clone(),
                g.file.text.clone(),
                text,
                config,
                replace,
                bind_plan,
            )
        };
        // Reserve any new port outside gateway.lock(). The active rule survives a bind or disk error.
        let mut socket = None;
        let mut additions = None;
        let mut released_local = None;
        if let Some((id, _, rule, Some((address, prior)))) = &bind_plan {
            let missing: Vec<_> = rule.protocol().sockets().iter().copied()
                .filter(|p| !prior.sockets().contains(p)).collect();
            additions = Some(PortListeners::bind(*address, &missing).await
                .with_context(|| format!("bind forward {id} at {address}"))?);
        } else if let Some((id, edit, rule, _)) = bind_plan {
            socket = Some(match Self::bind(&id, &rule).await {
                Ok(bound) => bound,
                Err(err)
                    if edit
                        && err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) =>
                {
                    let same_port_old = {
                        let mut g = gateway.lock().await;
                        let matches_same_port = matches!(
                            g.listeners.get(&id),
                            Some(Listener::Local(old))
                                if old.address.port() == rule.listen.port()
                                    && rule.protocol().sockets().iter().any(|p| g.config.forwards[&id].protocol().sockets().contains(p))
                        );
                        if matches_same_port {
                            let prior_rule = g.config.forwards[&id].clone();
                            let old = g.listeners.remove(&id).expect("local listener");
                            let prior_addr = old.state().address.unwrap_or(prior_rule.listen);
                            Some((old, prior_rule, prior_addr))
                        } else {
                            None
                        }
                    };
                    let Some((old, prior_rule, prior_addr)) = same_port_old else {
                        return Err(err);
                    };
                    // Rebinding the same port on a different interface (e.g. 127.0.0.1 -> 0.0.0.0)
                    // must release this rule's own listener first, restoring it on failure.
                    old.stop().await;
                    match Self::bind(&id, &rule).await {
                        Ok(bound) => {
                            released_local = Some((id.clone(), prior_rule, prior_addr));
                            bound
                        }
                        Err(retry_err) => {
                            if let Ok(restored) = PortListeners::bind(prior_addr, prior_rule.protocol().sockets()).await {
                                let mut g = gateway.lock().await;
                                let listener = g.start_listener(restored, &prior_rule);
                                g.listeners.insert(id.clone(), listener);
                            }
                            return Err(retry_err);
                        }
                    }
                }
                Err(err) => return Err(err),
            });
        }
        let saved = match Self::persist_file(path, base_text, next_text).await {
            Ok(saved) => saved,
            Err(err) => {
                drop(socket);
                if let Some((old_id, prior_rule, prior_addr)) = released_local
                    && let Ok(restored) = PortListeners::bind(prior_addr, prior_rule.protocol().sockets()).await
                {
                    let mut g = gateway.lock().await;
                    let listener = g.start_listener(restored, &prior_rule);
                    g.listeners.insert(old_id, listener);
                }
                return Err(err);
            }
        };
        let mut retired = Vec::new();
        let mut blocked = Vec::new();
        let mut resume = Vec::new();
        let to_stop = {
            let mut g = gateway.lock().await;
            let mut to_stop = None;
            match change {
                Command::SetPermission { .. } => {
                    // A peer may have created either kind of saved listener. Keep
                    // paused rules paused and remember which ones to restore.
                    for (name, listener) in &mut g.listeners {
                        let peer = &config.peers[&config.forwards[name].peer];
                        if !config.allows_forwarding(&peer.endpoint_id) {
                            blocked.push(std::mem::replace(listener, Listener::Blocked));
                        } else if matches!(listener, Listener::Blocked) {
                            resume.push(name.clone());
                        }
                    }
                }
                Command::SaveForward { id, .. } => {
                    let rule = &config.forwards[&id];
                    if let Some(additions) = additions {
                        let transport = g.transport.clone();
                        let slots = g.streams.clone();
                        let listener = g.listeners.get_mut(&id).expect("serialized local listener edit");
                        listener.update_destination(rule);
                        let Listener::Local(local) = listener else { unreachable!("local bind plan") };
                        retired = local.remove_unused(rule.protocol());
                        local.add_sockets(additions, &transport, &slots);
                    } else if replace {
                        to_stop = g.listeners.remove(&id);
                        let listener = match socket {
                            Some(socket) => g.start_listener(socket, rule),
                            None => g.remote_listener(rule),
                        };
                        g.listeners.insert(id, listener);
                    } else if let Some(listener) = g.listeners.get(&id) {
                        listener.update_destination(rule);
                    }
                }
                Command::RemoveForward { id, .. } => {
                    to_stop = g.listeners.remove(&id);
                }
                _ => {}
            }
            g.file.text = saved;
            g.apply_config(config);
            to_stop
        };
        for listener in blocked {
            listener.stop().await;
        }
        for name in resume {
            if let Err(err) = Self::set_forward_locked(gateway, &name, true, None, None).await {
                gateway.lock().await.listeners.insert(name, Listener::Failed(format!("{err:#}")));
            }
        }
        forward_listener::stop_tasks(retired).await;
        if let Some(old) = to_stop {
            old.stop().await;
        }
        Ok(())
    }

    async fn status_snapshot(gateway: &Mutex<Self>) -> Status {
        let path = gateway.lock().await.file.path.clone();
        let local = tokio::task::spawn_blocking(move || paxri_config::file::read_local(&path).ok())
            .await
            .ok()
            .flatten();
        let renewal = Self::ensure_invitation(gateway, false).await;
        let mut gateway = gateway.lock().await;
        if let Some(local) = &local {
            gateway.desktops.send_if_modified(|state| state.set_startup(local.gateway.startup));
        }
        let mut status = gateway.status_with_local(local);
        if let Err(error) = renewal {
            status.pairing.message = Some(format!("Pairing code unavailable: {error:#}"));
        }
        status
    }

    fn status_with_local(&mut self, local: Option<paxri_config::file::LocalSettings>) -> Status {
        let ticket = self.transport.current_ticket().to_string();
        let config = &self.config;
        let native = local.as_ref().map_or(&config.native, |p| &p.native);
        let mut gui = local.as_ref().map_or_else(|| config.gui.clone(), |p| p.gui.clone());
        Status {
            local_shell: self.transport.local_capabilities().shell,
            permissions: Some(config.policy()),
            peer_presence: true,
            desktop_lifetime: self.user_managed,
            udp_forwarding: true,
            dual_forwarding: true,
            adaptive_proxy_bypass: true,
            allow_multi_interface: Some(native.allow_multi_interface),
            network_log: true,
            network_restart_required: native.transport_changed(&self.active_native),
            native: Some(native.clone()),
            relays: Some(paxri_control::RelaySettingsStatus {
                configured: native.configured_relays().map(<[_]>::to_vec),
                nodes: self.transport.subscribe_relays().borrow().clone(),
                directory: Some(self.transport.directory.subscribe().borrow().clone()),
                directory_urls: native.directory_urls.clone(),
                turn_urls: native.turn.urls.clone(),
            }),
            turn: Some(paxri_control::TurnStatus {
                enabled: native.turn.enabled,
                probes: Some(self.transport.subscribe_turn_probes().borrow().clone()),
            }),
            startup: local
                .as_ref()
                .map_or(config.gateway.startup, |p| p.gateway.startup),
            ipc_transport: self.ipc_transport,
            configured_ipc_transport: Some(local.as_ref().map_or(config.gateway.ipc_transport, |p| p.gateway.ipc_transport)),
            default_shell: Some(self.managed.shells.borrow().0.clone()),
            shell_profiles: Some(local.as_ref().map_or(&config.gateway, |s| &s.gateway).shell_profiles.clone()),
            session_keep_alive: local.as_ref().map_or_else(
                || *self.managed.session_keep_alive.borrow(),
                |p| p.gateway.session_keep_alive,
            ),
            user_managed: self.user_managed,
            executable: std::env::current_exe().ok(),
            ipc_path: None,
            local_endpoint: None,
            config_path: Some(self.file.path.clone()),
            updates: Some(std::mem::take(&mut gui.updates)),
            terminal_ratios: Some(paxri_control::TerminalRatios::take_from(&mut gui)),
            gui,
            gui_reset: true,
            pairing: self.pairing.status(config),
            device_id: self.transport.id(),
            computer_name: gethostname::gethostname().to_string_lossy().into_owned(),
            device_name: config.device_name.clone(),
            ticket,
            peer_connections: Some(self.transport.connections()),
            peer_connection_phases: self.transport.connection_phases(),
            peer_last_status_change_ms: self.peer_change_times(),
            peer_platforms: config
                .peers
                .iter()
                .filter_map(|(name, peer)| Some((name.clone(), self.peer_platform(peer)?)))
                .collect(),
            peer_device_names: config.peers.iter()
                .filter_map(|(alias, peer)| Some((alias.clone(), self.peer_device_name(peer)?)))
                .collect(),
            peer_capabilities: config.peers.iter()
                .filter_map(|(name, peer)| Some((name.clone(), self.device_info_for(peer)?.capabilities)))
                .collect(),
            peers: config
                .peers
                .iter()
                .map(|(name, p)| (name.clone(), p.endpoint_id.clone()))
                .collect(),
            peer_forwards: None,
            forwards: self.forward_status(None),
        }
    }

    fn forward_status(&self, peer_id: Option<&str>) -> BTreeMap<String, ForwardStatus> {
        self.config
            .forwards
            .iter()
            .filter(|(_, rule)| {
                peer_id.is_none_or(|id| self.config.peers[&rule.peer].endpoint_id.eq_ignore_ascii_case(id))
            })
            .map(|(name, rule)| {
                let state = self
                    .listeners
                    .get(name)
                    .map(Listener::state)
                    .unwrap_or_default();
                let enabled = self.listeners.contains_key(name);
                let status = ForwardStatus {
                    protocol: rule.protocol(),
                    name: rule.name.clone(),
                    listen: rule.listen.to_string(),
                    bound: state.address.map(|a| a.to_string()),
                    peer: rule.peer.clone(),
                    direction: rule.direction,
                    target: rule.target.clone(),
                    enabled: Some(enabled),
                    error: state.error.or_else(|| {
                        if !enabled { return None; }
                        self.forward_protocol_error(rule, &self.config.peers[&rule.peer])
                    }),
                };
                (name.clone(), status)
            })
            .collect()
    }
}

async fn check_peer<'a>(
    gateway: &'a Mutex<Gateway>,
    selector: &str,
) -> Result<(tokio::sync::MutexGuard<'a, Gateway>, String)> {
    let (transport, name, expected_id) = {
        let state = gateway.lock().await;
        let (name, peer) = state.resolve_peer(selector)?;
        (state.transport.clone(), name.clone(), peer.endpoint_id.clone())
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(25),
        paxri_core::peer_platform(&*transport, &name),
    )
    .await
    .with_context(|| format!("Checking connection to {name} timed out"))??;
    let state = gateway.lock().await;
    anyhow::ensure!(
        state.config.peers.get(&name).is_some_and(|p| p.endpoint_id == expected_id),
        "Pairing changed while checking {name}"
    );
    Ok((state, name))
}

async fn reconnect_peer(gateway: &Mutex<Gateway>, selector: &str) -> Result<Status> {
    let (transport, name, expected_id) = {
        let state = gateway.lock().await;
        let (name, peer) = state.resolve_peer(selector)?;
        (state.transport.clone(), name.clone(), peer.endpoint_id.clone())
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(25),
        transport.reconnect_peer(&name),
    )
    .await
    .with_context(|| format!("Reconnecting to {name} timed out"))??;
    {
        let state = gateway.lock().await;
        anyhow::ensure!(
            state
                .config
                .peers
                .get(&name)
                .is_some_and(|p| p.endpoint_id == expected_id),
            "Pairing changed while reconnecting to {name}"
        );
    }
    Ok(Gateway::status_snapshot(gateway).await)
}

async fn serve_client(
    mut socket: ControlStream,
    gateway: Arc<Mutex<Gateway>>,
    management_slot: OwnedSemaphorePermit,
    shutdown: Option<tokio::sync::mpsc::Sender<ControlStream>>,
    legacy_delivery_ack: bool,
) -> Result<()> {
    let request = match paxri_control::receive_request(&mut socket).await {
        Ok(request) => request,
        Err(e) => return paxri_control::respond::<()>(&mut socket, Err(e)).await,
    };
    let respond_status = async |socket: &mut ControlStream, result: Result<Status>| {
        paxri_control::respond(socket, result.map(|s| s.for_client(request.dual_forwarding, request.temporary_startup))).await
    };
    let mut command = request.command;
    // Resolve only outgoing local requests. Transport authentication and incoming
    // stream authorization continue to use the complete public key.
    if let Command::ManagePeerForward { owner: peer, .. }
    | Command::Connect { peer, .. }
    | Command::ManagedTerminal { peer, .. }
    | Command::ForwardedTerminal { peer, .. }
    | Command::ForwardedShell { peer, .. }
    | Command::OpenTerminal { peer, .. }
    | Command::Exec { peer, .. }
    | Command::StartPipe { peer, .. }
    | Command::OpenFiles { peer, .. } = &mut command
    {
        let result = gateway.lock().await.canonicalize_peer(peer);
        if let Err(error) = result {
            return paxri_control::respond::<()>(&mut socket, Err(error)).await;
        }
    }
    match command {
        Command::ListForwards => {
            use tokio::io::AsyncReadExt;
            let status = tokio::select! {
                status = forward_management::list(&gateway) => status,
                _ = socket.read_u8() => return Ok(()),
            };
            respond_status(&mut socket, Ok(status)).await
        }
        Command::ManagePeerForward { owner, action } => {
            use tokio::io::AsyncReadExt;
            let listing = matches!(action, paxri_control::PeerForward::List);
            let result = tokio::select! {
                result = forward_management::change(&gateway, &owner, action) => result,
                _ = socket.read_u8(), if listing => return Ok(()),
            };
            respond_status(&mut socket, result).await
        }
        Command::Shutdown | Command::ShutdownForUpdate => {
            if let Some(sender) = shutdown {
                if matches!(command, Command::ShutdownForUpdate) {
                    let state = gateway.lock().await;
                    // A detached managed shell keeps its terminal slot even without a stream.
                    if state.terminal_slots.available_permits() != state.config.gateway.limits.max_terminal_sessions
                        || !reserve_idle(&state.streams, &state.incoming_streams,
                            state.config.gateway.limits.max_concurrent_streams as u32, &state.monitors)
                    {
                        drop(state);
                        return paxri_control::respond::<()>(&mut socket,
                            Err(anyhow::anyhow!(paxri_control::UPDATE_BUSY))).await;
                    }
                }
                sender
                    .send(socket)
                    .await
                    .map_err(|_| anyhow::anyhow!("Gateway is already stopping"))
            } else {
                paxri_control::respond::<()>(
                    &mut socket,
                    Err(anyhow::anyhow!(
                        "This gateway is managed by its external launcher"
                    )),
                )
                .await
            }
        }
        Command::Status => {
            respond_status(&mut socket, Ok(Gateway::status_snapshot(&gateway).await)).await
        }
        Command::PeerStatus { peer, check } => {
            let snapshot = if check {
                check_peer(&gateway, &peer).await.and_then(|(state, name)| state.peer_status(&name))
            } else {
                gateway.lock().await.peer_status(&peer)
            };
            paxri_control::respond(&mut socket, snapshot).await
        }
        Command::WatchNetworkLog => {
            use tokio::io::AsyncReadExt;
            let mut state = gateway.lock().await;
            let mut journal = state.transport.network_log();
            let slots = state.streams.clone();
            let permit = state.monitors.subscribe(slots);
            drop(state);
            drop(management_slot);
            let Some(_permit) = permit else {
                return paxri_control::respond::<()>(&mut socket, Err(anyhow::anyhow!("gateway stream limit reached"))).await;
            };
            paxri_control::respond(&mut socket, Ok(())).await?;
            let (mut reader, mut writer) = tokio::io::split(socket);
            tokio::select! {
                _ = reader.read_u8() => Ok(()),
                result = async {
                    let mut cursor = 0;
                    loop {
                        let rows = paxri_core::network_log::after(&journal.borrow_and_update(), cursor);
                        if let Some(last) = rows.last() { cursor = last.seq; }
                        paxri_control::write_network_log(&mut writer, &rows).await?;
                        if journal.changed().await.is_err() { return Ok(()); }
                    }
                } => result,
            }
        }
        Command::WatchPeerConnections | Command::WatchDesktop => {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut state = gateway.lock().await;
            let mut changes = state.transport.subscribe_peer_changes();
            let mut relays = state.transport.subscribe_relays();
            let mut turn_probes = state.transport.subscribe_turn_probes();
            let mut directory = state.transport.directory.subscribe();
            let mut info = state.transport.subscribe_device_info();
            let mut config = state.transport.subscribe_config();
            let desktop = matches!(command, Command::WatchDesktop).then(|| state.desktops.clone());
            let subscription = if desktop.is_some() {
                Some(Arc::new(management_slot))
            } else {
                drop(management_slot);
                let slots = state.streams.clone();
                state.monitors.subscribe(slots)
            };
            drop(state);
            let Some(_subscription) = subscription else {
                return paxri_control::respond::<()>(&mut socket, Err(anyhow::anyhow!("gateway stream limit reached"))).await;
            };
            let _desktop = desktop.map(temporary::Desktop::attach);
            paxri_control::respond(&mut socket, Ok(())).await?;
            let (mut reader, mut writer) = tokio::io::split(socket);
            tokio::select! {
                _ = reader.read_u8() => Ok(()),
                result = async {
                    loop {
                        writer.write_all(&[1]).await?;
                        let event = tokio::select! {
                            event = changes.changed() => event,
                            event = relays.changed() => event,
                            event = turn_probes.changed() => event,
                            event = directory.changed() => event,
                            event = info.changed() => event,
                            event = config.changed() => event,
                        };
                        if event.is_err() { return Ok(()); }
                    }
                } => result,
            }
        }
        Command::ReconnectPeer { peer } => {
            let snapshot = reconnect_peer(&gateway, &peer).await;
            respond_status(&mut socket, snapshot).await
        }
        Command::RefreshNodeDirectories => {
            gateway.lock().await.transport.directory.refresh();
            respond_status(&mut socket, Ok(Gateway::status_snapshot(&gateway).await)).await
        }
        Command::SetNative { change } => {
            let result = async {
                let io = lock_config_io(&gateway).await;
                let path = gateway.lock().await.file.path.clone();
                let saved = tokio::task::spawn_blocking(move || {
                    paxri_config::file::set_native(&path, change, false)
                })
                .await
                .context("set_native task panicked")??;
                {
                    let mut state = gateway.lock().await;
                    state.transport.directory.configure(saved.directory_urls.as_deref());
                    state.active_native.directory_urls = saved.directory_urls;
                }
                drop(io);
                Ok(Gateway::status_snapshot(&gateway).await)
            }
            .await;
            respond_status(&mut socket, result).await
        }
        Command::SetGateway { change } => {
            let result = async {
                let io = lock_config_io(&gateway).await;
                let path = gateway.lock().await.file.path.clone();
                let updated = tokio::task::spawn_blocking(move || {
                    paxri_config::file::set_gateway(&path, change, false)
                })
                .await
                .context("set_gateway task panicked")??;
                {
                    let gateway = gateway.lock().await;
                    gateway.managed.session_keep_alive.send_replace(updated.session_keep_alive);
                    gateway.managed.shells.send_replace((updated.shell, updated.shell_profiles));
                }
                drop(io);
                Ok(Gateway::status_snapshot(&gateway).await)
            }
            .await;
            respond_status(&mut socket, result).await
        }
        Command::SetGui { change } => {
            let result = async {
                let io = lock_config_io(&gateway).await;
                let path = gateway.lock().await.file.path.clone();
                tokio::task::spawn_blocking(move || {
                    paxri_config::file::set_gui(&path, change, false)
                })
                .await
                .context("set_gui task panicked")??;
                drop(io);
                Ok(Gateway::status_snapshot(&gateway).await)
            }
            .await;
            respond_status(&mut socket, result).await
        }
        Command::Unpair { peer, expected_id } => {
            let result = unpair::remove(&gateway, &peer, expected_id.as_deref()).await;
            respond_status(&mut socket, result).await
        }
        Command::PairingInvitation { refresh } => {
            let result = Gateway::ensure_invitation_with(&gateway, refresh, async |transport, direct_only| {
                transport.initial_pairing_ticket(direct_only).await
            }).await;
            let mut state = gateway.lock().await;
            let config = state.config.clone();
            let status = result.map(|()| state.pairing.status(&config));
            drop(state);
            paxri_control::respond(&mut socket, status).await
        }
        Command::JoinPairingAndWait { code } => {
            let started = gateway.lock().await.join_pairing(&code, &gateway);
            let result = async {
                started?.wait().await?
                    .context("Pairing request canceled")
            }.await;
            paxri_control::respond(&mut socket, result).await
        }
        Command::RefreshPairingCode
        | Command::CancelPairing
        | Command::JoinPairing { .. }
        | Command::AnswerPairing { .. } => {
            let outcome = match command {
                Command::RefreshPairingCode => Gateway::ensure_invitation(&gateway, true).await,
                Command::CancelPairing => async {
                    let finished = gateway.lock().await.pairing.cancel()?;
                    finished.wait().await.map(drop)
                }.await,
                Command::JoinPairing { code } => {
                    gateway.lock().await.join_pairing(&code, &gateway).map(drop)
                }
                Command::AnswerPairing {
                    device_id,
                    request_id,
                    accept,
                } => Gateway::answer_pairing(&gateway, &device_id, request_id.as_deref(), accept).await,
                _ => unreachable!(),
            };
            let result = match outcome {
                Ok(()) => Ok(Gateway::status_snapshot(&gateway).await),
                Err(e) => Err(e),
            };
            respond_status(&mut socket, result).await
        }
        Command::SetForward {
            id,
            enabled,
            expected_peer,
        } => {
            let result = match Gateway::set_forward(&gateway, &id, enabled, expected_peer.as_deref(), None).await {
                Ok(()) => Ok(Gateway::status_snapshot(&gateway).await),
                Err(e) => Err(e),
            };
            respond_status(&mut socket, result).await
        }
        Command::CreatePausedForward { .. }
        | Command::SaveForward { .. }
        | Command::RemoveForward { .. }
        | Command::SetPermission { .. }
        | Command::SetDeviceName { .. } => {
            let result = match Gateway::change_settings(&gateway, command).await {
                Ok(()) => Ok(Gateway::status_snapshot(&gateway).await),
                Err(e) => Err(e),
            };
            respond_status(&mut socket, result).await
        }
        Command::LocalTerminal { action } => {
            use paxri_terminal::managed::Request;
            let (host, permit) = {
                let state = gateway.lock().await;
                (state.managed.clone(), state.streams.clone().try_acquire_owned())
            };
            drop(management_slot);
            let Ok(_permit) = permit else {
                return paxri_control::respond::<()>(&mut socket, Err(anyhow::anyhow!("gateway stream limit reached"))).await;
            };
            if matches!(action, Request::ListShells) {
                return paxri_control::respond(&mut socket, host.list_shells().await).await;
            }
            let attach = action.attaches();
            let (mut stream, keys) = match host.local(action).await {
                Ok(pair) => pair,
                Err(error) => return paxri_control::respond::<()>(&mut socket, Err(error)).await,
            };
            paxri_control::respond(&mut socket, Ok(keys)).await?;
            if attach {
                paxri_control::relay_framed(socket, &mut stream).await?;
            }
            Ok(())
        }
        command @ (Command::ManagedTerminal { .. } | Command::ForwardedTerminal { .. } | Command::ForwardedShell { .. }) => {
            use paxri_core::PeerSession;
            use paxri_terminal::managed::{self, Request};
            use tokio::io::AsyncReadExt;
            let (peer, action, local) = match command {
                Command::ManagedTerminal { action: Request::CreateForwarded(..) | Request::AttachForwarded(..), .. } =>
                    return paxri_control::respond::<()>(&mut socket, Err(anyhow::anyhow!("Forwarding requires a local attachment"))).await,
                Command::ManagedTerminal { action: Request::CreateShell(_, _, _, f), .. } if f.enabled() =>
                    return paxri_control::respond::<()>(&mut socket, Err(anyhow::anyhow!("Forwarding requires a local attachment"))).await,
                Command::ManagedTerminal { peer, action } => (peer, action, None),
                Command::ForwardedShell { peer, key, size, shell, local } =>
                    (peer, Request::CreateShell(key, size, shell, Default::default()), Some(local)),
                Command::ForwardedTerminal { peer, key, size, attach, local } =>
                    (peer, if attach { Request::Attach(key, size) } else { Request::Create(key, size) }, Some(local)),
                _ => unreachable!(),
            };
            let (transport, access) = {
                let state = gateway.lock().await;
                let access = state.transport.online_session(&peer).and_then(|session| {
                    if state.config.peers.get(&peer).and_then(|p| state.device_info_for(p))
                        .is_some_and(|info| !info.capabilities.managed_terminals) {
                        anyhow::bail!("Update the remote gateway to use managed terminal sessions");
                    }
                    let permit = state.streams.clone().try_acquire_owned().context("gateway stream limit reached")?;
                    let caps = state.device_info.borrow().get(&session.peer_id()).map(|info| info.capabilities).unwrap_or_default();
                    anyhow::ensure!(!action.selects_shell() || caps.shell_selection,
                        "Update the remote gateway to list or select shells");
                    let (action, lease) = if let Some(local) = local {
                        anyhow::ensure!(caps.terminal_forwarding, "The peer does not advertise terminal forwarding. Use an updated Unix gateway.");
                        anyhow::ensure!(state.config.allows_forwarding(&session.peer_id()), "Port forwarding denied for this device");
                        let (forwards, lease) = state.reverse_routes.shell(&session.peer_id(), local)?;
                        let action = match action {
                            Request::Create(key, size) => Request::CreateForwarded(key, size, forwards),
                            Request::CreateShell(key, size, shell, _) => Request::CreateShell(key, size, shell, forwards),
                            Request::Attach(key, size) => Request::AttachForwarded(key, size, forwards),
                            _ => unreachable!(),
                        };
                        (action, Some(lease))
                    } else { (action, None) };
                    Ok((session, permit, action, lease, caps))
                });
                (state.transport.clone(), access)
            };
            drop(management_slot);
            let (session, _permit, action, _forwarding_lease, caps) = match access {
                Ok(result) => result,
                Err(e) => return paxri_control::respond::<()>(&mut socket, Err(e)).await,
            };
            if matches!(action, Request::ListShells) {
                let id = session.peer_id();
                let result = tokio::select! {
                    shells = managed::list_shells(transport.as_ref(), &id) => shells,
                    _ = socket.read_u8() => return Ok(()),
                };
                return paxri_control::respond(&mut socket, result).await;
            }
            if matches!(action, Request::List) {
                let id = session.peer_id();
                let result = tokio::select! {
                    keys = managed::list(transport.as_ref(), &id) => keys,
                    _ = socket.read_u8() => return Ok(()),
                };
                return paxri_control::respond(&mut socket, result).await;
            }
            if let Request::Forwarding(key) = action {
                if !caps.terminal_forwarding_info {
                    return paxri_control::respond(&mut socket, Ok(managed::ForwardingFeatures::default())).await;
                }
                let id = session.peer_id();
                let result = tokio::select! {
                    features = managed::forwarding_features(transport.as_ref(), &id, key) => features,
                    _ = socket.read_u8() => return Ok(()),
                };
                return paxri_control::respond(&mut socket, result).await;
            }
            let attach = action.attaches();
            let opened = tokio::select! {
                biased;
                _ = socket.read_u8() => return Ok(()),
                result = managed::request(session.clone(), action) => result,
            };
            let (mut stream, keys) = match opened {
                Ok(result) => result,
                Err(error) => {
                    if error.is::<tokio::time::error::Elapsed>() {
                        transport.start_connection_probe(&session);
                    }
                    return paxri_control::respond::<()>(&mut socket, Err(error)).await;
                }
            };
            paxri_control::respond(&mut socket, Ok(keys)).await?;
            if attach {
                paxri_control::relay_framed(socket, &mut stream).await?;
            }
            Ok(())
        }
        open @ (Command::Connect { .. }
        | Command::OpenTerminal { .. }
        | Command::Exec { .. }
        | Command::StartPipe { .. }
        | Command::OpenFiles { .. }) => {
            let (transport, permit) = {
                let gateway = gateway.lock().await;
                let required = match &open {
                    Command::OpenTerminal { peer, .. } => Some((peer, true)),
                    Command::Exec { peer, .. } | Command::StartPipe { peer, .. } => Some((peer, false)),
                    _ => None,
                };
                if let Some((name, shell)) = required
                    && let Some(info) = gateway.config.peers.get(name).and_then(|p| gateway.device_info_for(p))
                    && !(if shell { info.capabilities.shell } else { info.capabilities.exec })
                {
                    let service = if shell { "an interactive shell" } else { "command execution" };
                    let error = anyhow::anyhow!("{name} does not host {service}");
                    drop(gateway);
                    return paxri_control::respond::<()>(&mut socket, Err(error)).await;
                }
                (
                    gateway.transport.clone(),
                    gateway.streams.clone().try_acquire_owned(),
                )
            };
            let Ok(_permit) = permit else {
                return paxri_control::respond::<()>(
                    &mut socket,
                    Err(anyhow::anyhow!("gateway stream limit reached")),
                )
                .await;
            };
            drop(management_slot);
            if let Command::Connect { peer, target, delivery_ack } = open {
                let mut stream = match paxri_core::open_tcp(&*transport, &peer, &target).await {
                    Ok(stream) => stream,
                    Err(e) => return paxri_control::respond::<()>(&mut socket, Err(e)).await,
                };
                let confirm_delivery = paxri_control::accept_tcp(&mut socket, delivery_ack, legacy_delivery_ack).await?;
                let (reader, writer) = tokio::io::split(&mut stream);
                paxri_control::bridge(&mut socket, reader, writer).await
                    .with_context(|| format!("stream to {peer}/{target}"))?;
                if confirm_delivery {
                    paxri_control::respond(&mut socket, stream.wait_for_delivery().await).await?;
                }
                return Ok(());
            }
            let pipe = matches!(open, Command::StartPipe { .. });
            let opened = async {
                use paxri_core::{PeerSession, Transport};
                let peer = match &open {
                    Command::OpenTerminal { peer, .. }
                    | Command::Exec { peer, .. }
                    | Command::StartPipe { peer, .. }
                    | Command::OpenFiles { peer, .. } => peer.clone(),
                    _ => unreachable!(),
                };
                // Drive the peer connection state machine (Disconnected/Initializing/Reconnecting -> Connected)
                // uniformly across shell, exec, file transfer, and port forwarding.
                let session = transport.session(&peer).await?;
                let result = match open {
                    Command::OpenTerminal { size, .. } => {
                        terminal::open_shell(transport.as_ref(), &session.peer_id(), size).await
                    }
                    Command::Exec {
                        size, invocation, ..
                    } => terminal::open(session.clone(), size, invocation).await,
                    Command::StartPipe { invocation, .. } => {
                        terminal::start_pipe(session.clone(), invocation).await
                    }
                    Command::OpenFiles { download, .. } => {
                        paxri_control::file_stream(&session, download).await
                    }
                    _ => unreachable!(),
                };
                if let Err(ref error) = result
                    && error.is::<tokio::time::error::Elapsed>()
                {
                    transport.start_connection_probe(&session);
                }
                result
            };
            use tokio::io::AsyncReadExt;
            let opened = tokio::select! {
                result = opened => result,
                _ = socket.read_u8() => return Ok(()),
            };
            let stream = match opened {
                Ok(connection) => connection,
                Err(e) => return paxri_control::respond::<()>(&mut socket, Err(e)).await,
            };
            paxri_control::respond(&mut socket, Ok(())).await?;
            if pipe {
                paxri_control::relay_pipe(socket, stream).await
            } else {
                paxri_control::relay_framed(socket, stream).await
            }
        }
    }
}

async fn run(
    options: Options,
    pipe: &mut Option<ControlStream>,
    stop: impl Future<Output = Result<()>>,
    ready: impl FnOnce() -> Result<()>,
) -> Result<()> {
    #[cfg(unix)]
    account::unix::configure(&options.config, options.shell_uid)?;
    let private = pipe.is_some();
    let profile = std::path::absolute(&options.config)?;
    let profile_dir = profile.parent().context("Missing profile directory")?;
    let key = if options.user_managed {
        std::fs::create_dir_all(profile_dir)?;
        // A login keyring may be unavailable before the first interactive login.
        // Leave existing boot identities in their current format.
        if options.key.try_exists()?
            && paxri_config::file::startup(&profile)? == paxri_config::startup::Startup::System
        {
            paxri_native::identity::load(&options.key)?
        } else {
            paxri_native::identity::init(&options.key)?
        }
    } else {
        paxri_native::identity::load(&options.key)?
    };
    let _profile_lock = temporary::acquire_identity(&options.key, private).await?;
    let profile = paxri_config::file::resolve_owned_profile(&profile)?;
    if options.user_managed {
        paxri_config::file::init(&profile)?;
    }
    let (text, config) = paxri_config::file::read_gateway(&profile)?;
    let ipc_transport = if private || cfg!(windows) { IpcTransport::Fifo } else {
        options.ipc_transport.unwrap_or(config.gateway.ipc_transport)
    };
    let (path, mut listener) = if options.no_ipc || private {
        (None, None)
    } else {
        let path = options.ipc.unwrap_or_else(paxri_ipc::default_address);
        let listener = paxri_ipc::bind_shared(&path, ipc_transport).await
            .with_context(|| format!("bind IPC {}", path.display()))?;
        #[cfg(unix)]
        let path = std::path::absolute(path)?;
        (Some(path), Some(listener))
    };
    let path = path.as_ref();
    let tools = terminal::SessionTools::new(path.cloned(), profile_dir);
    let config = Arc::new(config);
    let (pair_tx, mut pair_requests) = tokio::sync::mpsc::channel(gateway_queue::PAIRING_REQUESTS);
    let (stream_tx, stream_rx) = tokio::sync::mpsc::channel(gateway_queue::INCOMING_STREAMS);
    let (address_tx, mut peer_addresses) = tokio::sync::mpsc::channel(gateway_queue::PEER_ADDRESSES);
    let (transport, router, mapping) = paxri_native::gateway::start(
        key,
        &profile,
        config.clone(),
        options.no_relay,
        terminal::capabilities(),
        pair_tx,
        stream_tx,
        address_tx,
    )
    .await?;
    let mut clients = JoinSet::new();
    let state = Gateway::new(transport, tools.clone(), SettingsFile { path: profile.canonicalize()?, text },
        config.clone(), options.no_relay, options.user_managed, (!options.no_ipc).then_some(ipc_transport));
    let routes = state.reverse_routes.clone();
    let stream_config = state.transport.subscribe_config();
    let mut peer_changes = state.peer_changes.clone();
    peer_changes.mark_changed();
    let mut device_info = state.device_info.clone();
    let desktop_closed = temporary::last_desktop_closed(state.desktops.subscribe());
    tokio::pin!(desktop_closed);
    let gateway = Arc::new(Mutex::new(state));
    if listener.is_some() && let Err(e) = Gateway::ensure_invitation(&gateway, false).await {
        gateway.lock().await.pairing.message = Some(format!("Pairing code unavailable: {e:#}"));
    }
    for name in config.forwards.keys() {
        if let Err(err) = Gateway::set_forward(&gateway, name, true, None, None).await {
            let message = format!("{err:#}");
            log::warn!("Starting forward {name}: {message}");
            gateway
                .lock()
                .await
                .listeners
                .insert(name.clone(), Listener::Failed(message));
        }
    }
    if let Some(path) = path.filter(|_| options.user_managed) {
        let config_path = gateway.lock().await.file.path.clone();
        let ipc_path = path.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            paxri_config::file::record_gateway_address(&config_path, &ipc_path)
        })
        .await
        .unwrap_or_else(|e| Err(e.into()))
        {
            log::warn!("Could not record local gateway address: {error:#}");
        }
    }
    ready()?;
    let (transport, transport_id) = {
        let g = gateway.lock().await;
        (g.transport.clone(), g.transport.id())
    };
    if let Some(mut pipe) = pipe.take() {
        paxri_control::respond(&mut pipe, Ok(())).await?;
        listener = Some(Box::new(paxri_ipc::pipe_server(pipe)));
    }
    if let Some(path) = path {
        log::info!("gateway {transport_id} ready at {}", path.display());
    } else if options.no_ipc {
        log::info!("gateway {transport_id} ready (local IPC disabled)");
    } else {
        log::info!("gateway {transport_id} ready on private IPC");
    }
    clients.spawn(terminal::watch_capabilities(transport.clone()));
    clients.spawn(transport.clone().announce_presence());
    clients.spawn(streams::serve(
        stream_rx, stream_config, routes, gateway.clone(), tools,
    ));
    let management = Arc::new(Semaphore::new(
        paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS,
    ));
    clients.spawn(platforms::fill_missing(gateway.clone()));
    clients.spawn(unpair::retry_pending(gateway.clone()));
    // Run periodic disk persistence on dedicated background tasks so the main accept loop never stalls.
    {
        let gateway = gateway.clone();
        clients.spawn(async move {
            while peer_changes.changed().await.is_ok() {
                if let Err(err) = Gateway::persist_peer_changes(&gateway).await {
                    log::warn!("Saving peer connection times: {err:#}");
                }
            }
        });
    }
    {
        let gateway = gateway.clone();
        clients.spawn(async move {
            while device_info.changed().await.is_ok() {
                if let Err(err) = Gateway::persist_peer_info(&gateway).await {
                    log::warn!("Saving peer information: {err:#}");
                }
            }
        });
    }
    {
        let gateway = gateway.clone();
        clients.spawn(async move {
            while let Some(ticket) = peer_addresses.recv().await {
                if let Err(err) = Gateway::update_peer_ticket(&gateway, ticket).await {
                    log::warn!("Saving peer addresses: {err:#}");
                }
            }
        });
    }
    tokio::pin!(stop);
    let (shutdown, mut requests) = tokio::sync::mpsc::channel(1);
    let shutdown = options.user_managed.then_some(shutdown);
    let (result, reply) = loop {
        tokio::select! {
            result = &mut stop => break (result, None),
            () = &mut desktop_closed, if options.user_managed && !private => break (Ok(()), None),
            Some(client) = requests.recv(), if shutdown.is_some() => break (Ok(()), Some(client)),
            Some(request) = pair_requests.recv() => {
                use paxri_native::gateway::pairing::{Incoming, Decision};
                match request {
                    Incoming::Join(join) if options.no_ipc => {
                        let _ = join.reply.send(Decision::Rejected("New pairing is disabled on this gateway".into()));
                    }
                    Incoming::Join(join) => gateway.lock().await.pairing.receive(join),
                    Incoming::Unpair { authenticated_id, pairing_id, reply } => {
                        let gateway = gateway.clone();
                        clients.spawn(async move {
                            let result = unpair::receive_unpair(&gateway, &authenticated_id, pairing_id.as_deref()).await;
                            let _ = reply.send(result.map_err(|e| {
                                log::warn!("Unpairing {authenticated_id}: {e:#}");
                                "Could not save the unpair request".into()
                            }));
                        });
                    }
                }
            }
            accepted = async {
                let slot = management.clone().acquire_owned().await?;
                let Some(listener) = listener.as_mut() else { return std::future::pending().await };
                let stream = listener.accept_stream().await?;
                Ok::<_, anyhow::Error>(stream.map(|stream| (stream, slot)))
            }, if !options.no_ipc => {
                let Some((socket, management_slot)) = accepted? else { break (Ok(()), None) };
                let gateway = gateway.clone();
                let shutdown = shutdown.clone();
                clients.spawn(async move {
                    if let Err(e) = serve_client(socket, gateway, management_slot, shutdown, private).await {
                        log::warn!("IPC client: {e:#}");
                    }
                });
            },
            _ = clients.join_next(), if !clients.is_empty() => {}
        }
    };
    let pending_pairing = {
        let mut state = gateway.lock().await;
        state.managed.shutdown();
        state.pairing.finish_on_shutdown()
    };
    if let Some(result) = pending_pairing { let _ = result.wait().await; }
    gateway.lock().await.pairing = Default::default();
    drop(pair_requests);
    clients.shutdown().await;
    if let Some(mapping) = mapping {
        mapping.stop().await;
    }
    let result = result.and(router.shutdown().await.map_err(anyhow::Error::from));
    if let Err(err) = Gateway::persist_peer_changes(&gateway).await {
        log::warn!("Saving peer connection times: {err:#}");
    }
    if result.is_ok() { log::info!("gateway {transport_id} stopped"); }
    drop(gateway);
    drop(_profile_lock);
    drop(listener);
    if let Some(mut client) = reply {
        paxri_control::respond(
            &mut client,
            result
                .as_ref()
                .map(|_| ())
                .map_err(|e| anyhow::anyhow!("{e:#}")),
        )
        .await?;
    }
    result
}

async fn signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { r = tokio::signal::ctrl_c() => r?, _ = term.recv() => {} }
    }
    #[cfg(windows)]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

#[cfg(windows)]
mod windows;

mod diagnostics;

fn main() -> std::process::ExitCode {
    #[cfg(unix)]
    if let Err(error) = account::unix::launch_if_requested() {
        eprintln!("paxri: {error:#}");
        return std::process::ExitCode::FAILURE;
    }
    match start() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            diagnostics::record_failure(&error);
            std::process::ExitCode::FAILURE
        }
    }
}

fn start() -> Result<()> {
    #[cfg(windows)]
    terminal::launch_if_requested()?;
    diagnostics::init();
    let mut matches = GatewayCommand::augment_subcommands(Options::command())
        .subcommand_negates_reqs(true)
        .get_matches();
    if matches.subcommand().is_some() {
        let runtime = paxri_native::gateway::runtime()?;
        return match GatewayCommand::from_arg_matches_mut(&mut matches)? {
            GatewayCommand::Probe { command } => runtime.block_on(probe::run(command)),
        };
    }
    let mut options = Options::from_arg_matches_mut(&mut matches)?;
    #[cfg(windows)]
    if !options.windows_service && let Some(worker) = account::standard_worker()? {
        let code = paxri_ipc::windows_account::wait(worker)?;
        anyhow::ensure!(code == 0, "Standard gateway exited with code {code}");
        return Ok(());
    }
    if let Some(path) = options.fifo.take() {
        return paxri_native::gateway::runtime()?.block_on(async {
            let mut pipe = Some(paxri_ipc::fifo::connect(&path).await
                .with_context(|| format!("open private gateway pipe {}", path.display()))?);
            let result = run(options, &mut pipe, std::future::pending(), || Ok(())).await;
            if let Err(error) = &result && let Some(mut pipe) = pipe {
                diagnostics::record_failure(error);
                let _ = paxri_control::respond::<()>(&mut pipe, Err(anyhow::anyhow!("{error:#}"))).await;
            }
            result
        });
    }
    #[cfg(windows)]
    if options.windows_service {
        return windows::dispatch();
    }
    #[cfg(windows)]
    if options.user_managed {
        // Detached processes have no console control handler. Local IPC owns shutdown.
        return paxri_native::gateway::runtime()?.block_on(run(
            options,
            &mut None,
            std::future::pending(),
            || Ok(()),
        ));
    }
    paxri_native::gateway::runtime()?.block_on(run(options, &mut None, signal(), || Ok(())))
}
