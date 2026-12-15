//! App-private CLI access to an existing, device-ID-keyed mobile gateway.
//! No listener is exposed on the network. Pairing and policy changes stay in the app.
use anyhow::{Context, Result, bail, ensure};
use paxri_config::{Config, startup::IpcTransport};
use paxri_control::{Command, ControlStream, PeerForward, PeerStatus, Status, respond};
use paxri_core::{PeerSession, Transport};
use paxri_native::gateway::{NativeSession, NativeTransport};
use paxri_terminal::managed::{self, Key, Request};
use paxri_terminal_host::Registry;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, sync::Semaphore, task::JoinSet};

struct Gateway {
    transport: Arc<NativeTransport>,
    terminals: Arc<Registry>,
    name: fn() -> String,
    slots: Arc<Semaphore>,
}

/// Bind before returning so the first shell can issue commands immediately.
pub async fn listen(
    path: &Path,
    transport: Arc<NativeTransport>,
    terminals: Arc<Registry>,
    name: fn() -> String,
) -> Result<tokio::task::JoinHandle<()>> {
    let mut listener = paxri_ipc::bind_shared(path, IpcTransport::Socket).await?;
    let max = transport.subscribe_config().borrow().gateway.limits.max_concurrent_streams;
    let gateway = Arc::new(Gateway { transport, terminals, name, slots: Arc::new(Semaphore::new(max)) });
    #[cfg(target_os = "android")]
    {
        // A registry outlives individual PTYs. Do not keep the gateway alive through it.
        let weak = Arc::downgrade(&gateway);
        *gateway.terminals.termux_cli.lock().expect("Termux handler") = Some(Arc::new(move |stream| {
            let gateway = weak.upgrade();
            Box::pin(async move {
                let gateway = gateway.context("Android gateway stopped")?;
                gateway.serve(stream, Access::Termux).await
            })
        }));
    }
    Ok(tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                _ = tasks.join_next(), if !tasks.is_empty() => {}
                result = listener.accept_stream(), if tasks.len() < max + paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS => {
                    match result {
                        Ok(Some(socket)) => {
                            let gateway = gateway.clone();
                            tasks.spawn(async move {
                                if let Err(e) = gateway.serve(socket, Access::Private).await {
                                    log::debug!("Embedded CLI connection: {e:#}");
                                }
                            });
                        }
                        Ok(None) => break,
                        Err(error) => {
                            log::warn!("Accepting embedded CLI connection: {error}");
                            tokio::time::sleep(Duration::from_millis(250)).await;
                        }
                    }
                }
            }
        }
    }))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Private,
    Termux,
}

enum Reply {
    Status(Box<Status>),
    Peer(PeerStatus),
    Terminal(Vec<Key>, Option<ControlStream>),
    Shells(Vec<managed::ShellChoice>),
    Framed(ControlStream),
    Tcp(<NativeSession as PeerSession>::Stream, Option<bool>),
}

// Device IDs and unique prefixes take precedence over advertised display names.
// Never choose the first device when two names collide.
fn resolve(config: &Config, selector: &str) -> Result<String> {
    if selector.len() >= 4 && selector.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(config.resolve_peer(selector)?.0.clone());
    }
    let mut matches = config.peers.iter().filter(|(_, p)| p.device_name.as_deref() == Some(selector));
    let (id, _) = matches.next().with_context(|| format!("Unknown paired device {selector:?}"))?;
    ensure!(matches.next().is_none(), "Ambiguous device name {selector:?}. Use a device ID.");
    Ok(id.clone())
}

impl Gateway {
    fn config(&self) -> Arc<Config> {
        self.transport.subscribe_config().borrow().clone()
    }

    fn status(&self, access: Access) -> Status {
        let transport = &self.transport;
        let config = self.config();
        let native = &config.native;
        let mut status = Status {
            local_shell: access == Access::Private,
            peer_presence: true,
            udp_forwarding: true,
            dual_forwarding: true,
            ipc_transport: Some(IpcTransport::Socket),
            session_keep_alive: *self.terminals.session_keep_alive.borrow(),
            device_id: transport.id(),
            device_name: Some((self.name)()),
            ticket: transport.current_ticket().to_string(),
            peer_connections: Some(transport.connections()),
            peer_connection_phases: transport.connection_phases(),
            relays: Some(paxri_control::RelaySettingsStatus {
                configured: native.configured_relays().map(<[_]>::to_vec),
                nodes: transport.subscribe_relays().borrow().clone(),
                directory: Some(transport.directory.subscribe().borrow().clone()),
                directory_urls: native.directory_urls.clone(),
                turn_urls: native.turn.urls.clone(),
            }),
            ..Status::default()
        };
        let info = transport.subscribe_device_info();
        let live = info.borrow();
        for (id, peer) in &config.peers {
            let current = live.get(id);
            status.peers.insert(id.clone(), id.clone());
            if let Some(name) = current.and_then(|p| p.device_name.as_ref()).or(peer.device_name.as_ref()) {
                status.peer_device_names.insert(id.clone(), name.clone());
            }
            if let Some(platform) = current.map(|p| p.platform).or(peer.platform) {
                status.peer_platforms.insert(id.clone(), platform);
            }
            if let Some(caps) = current.map(|p| p.capabilities).or(peer.capabilities) {
                status.peer_capabilities.insert(id.clone(), caps);
            }
            if let Some(time) = peer.last_status_change_ms {
                status.peer_last_status_change_ms.insert(id.clone(), time);
            }
        }
        status
    }

    async fn serve(&self, mut socket: ControlStream, access: Access) -> Result<()> {
        let request = match paxri_control::receive_request(&mut socket).await {
            Ok(req) => req,
            Err(e) => return respond::<()>(&mut socket, Err(e)).await,
        };
        let _slot = match &request.command {
            Command::OpenTerminal { .. } | Command::ManagedTerminal { .. } | Command::LocalTerminal { .. }
            | Command::Exec { .. } | Command::StartPipe { .. } | Command::OpenFiles { .. }
            | Command::Connect { .. } => match self.slots.try_acquire() {
                Ok(slot) => Some(slot),
                Err(_) => return respond::<()>(&mut socket, Err(anyhow::anyhow!("gateway stream limit reached"))).await,
            },
            _ => None,
        };
        let pipe = matches!(request.command, Command::StartPipe { .. });
        let reply = tokio::select! {
            _ = socket.read_u8() => return Ok(()),
            result = self.dispatch(request.command, access) => result,
        };
        match reply {
            Err(error) => respond::<()>(&mut socket, Err(error)).await,
            Ok(Reply::Status(status)) => respond(&mut socket, Ok(status.for_client(request.dual_forwarding, request.temporary_startup))).await,
            Ok(Reply::Peer(peer)) => respond(&mut socket, Ok(peer)).await,
            Ok(Reply::Shells(choices)) => respond(&mut socket, Ok(choices)).await,
            Ok(Reply::Terminal(keys, stream)) => {
                respond(&mut socket, Ok(keys)).await?;
                if let Some(stream) = stream {
                    paxri_control::relay_framed(socket, stream).await?;
                }
                Ok(())
            }
            Ok(Reply::Framed(stream)) => {
                respond(&mut socket, Ok(())).await?;
                if pipe {
                    paxri_control::relay_pipe(socket, stream).await
                } else {
                    paxri_control::relay_framed(socket, stream).await
                }
            }
            Ok(Reply::Tcp(mut stream, ack)) => {
                let confirm = paxri_control::accept_tcp(&mut socket, ack, false).await?;
                let (reader, writer) = tokio::io::split(&mut stream);
                paxri_control::bridge(&mut socket, reader, writer).await?;
                if confirm {
                    respond(&mut socket, stream.wait_for_delivery().await).await?;
                }
                Ok(())
            }
        }
    }

    async fn dispatch(&self, command: Command, access: Access) -> Result<Reply> {
        // Termux runs under a separate Android UID. Allow peer operations
        // explicitly so new private gateway commands stay private by default.
        if access == Access::Termux {
            match &command {
                Command::Status | Command::PeerStatus { .. } | Command::ListForwards
                | Command::OpenTerminal { .. } | Command::ManagedTerminal { .. }
                | Command::Connect { .. } | Command::Exec { .. } | Command::StartPipe { .. }
                | Command::OpenFiles { .. } => {}
                Command::ManagePeerForward {
                    action: PeerForward::List | PeerForward::Edit { .. }
                        | PeerForward::SetEnabled { .. } | PeerForward::Remove { .. }, ..
                } => {}
                Command::LocalTerminal { .. } => bail!("Use paxri shell DEVICE from Termux. Manage local sessions in Paxri."),
                _ => bail!("Manage this device in the Paxri app"),
            }
        }
        let transport = self.transport.as_ref();
        let config = self.config();
        let id = |peer: &str| resolve(&config, peer);
        match command {
            Command::Status => {}
            Command::RefreshNodeDirectories => transport.directory.refresh(),
            Command::PeerStatus { peer, check } => {
                let id = id(&peer)?;
                if check {
                    tokio::time::timeout(Duration::from_secs(25), paxri_core::peer_platform(transport, &id)).await??;
                }
                let status = self.status(access);
                ensure!(status.peers.contains_key(&id), "Device is no longer paired");
                let phase = status.peer_phase(&id);
                return Ok(Reply::Peer(PeerStatus {
                    peer: id.clone(),
                    platform: status.peer_platform(&id),
                    capabilities: status.peer_capabilities.get(&id).copied(),
                    state: phase.label(true).into(),
                    phase,
                    connections: Some(status.connections_for(&id).unwrap_or_default().to_vec()),
                    device_id: id,
                }));
            }
            Command::LocalTerminal { action } => {
                if matches!(action, Request::ListShells) {
                    return Ok(Reply::Shells(self.terminals.list_shells().await?));
                }
                let attach = action.attaches();
                let (stream, keys) = self.terminals.local(action).await?;
                return Ok(Reply::Terminal(keys, attach.then(|| Box::new(stream) as ControlStream)));
            }
            Command::ManagedTerminal { peer, action } => {
                let id = id(&peer)?;
                if action.selects_shell() {
                    let supported = transport.subscribe_device_info().borrow().get(&id)
                        .is_some_and(|info| info.capabilities.shell_selection);
                    ensure!(supported, "Update the remote gateway to list or select shells");
                }
                let attach = action.attaches();
                match action {
                    Request::ListShells => return Ok(Reply::Shells(managed::list_shells(transport, &id).await?)),
                    Request::CreateShell(_, _, _, f) if !f.enabled() => {}
                    Request::List => return Ok(Reply::Terminal(managed::list(transport, &id).await?, None)),
                    Request::Create(..) | Request::Attach(..) | Request::End(_) => {}
                    _ => bail!("Android does not support terminal forwarding"),
                }
                let session = transport.online_session(&id)?;
                let (stream, keys) = managed::request(session, action).await?;
                return Ok(Reply::Terminal(keys, attach.then(|| Box::new(stream) as ControlStream)));
            }
            Command::Connect { peer, target, delivery_ack } => {
                let stream = paxri_core::open_tcp(transport, &id(&peer)?, &target).await?;
                return Ok(Reply::Tcp(stream, delivery_ack));
            }
            Command::OpenTerminal { ref peer, .. } | Command::Exec { ref peer, .. }
            | Command::StartPipe { ref peer, .. } | Command::OpenFiles { ref peer, .. } => {
                let id = id(peer)?;
                let session = transport.session(&id).await?;
                let caps = transport.subscribe_device_info().borrow().get(&id).map(|p| p.capabilities);
                let result = match command {
                    Command::OpenTerminal { size, .. } => {
                        ensure!(caps.is_none_or(|c| c.shell && c.managed_terminals), "Device does not host managed shells");
                        paxri_terminal::open_shell(transport, &id, size).await
                    }
                    Command::OpenFiles { download, .. } => paxri_control::file_stream(&session, download).await,
                    Command::Exec { size, invocation, .. } => {
                        ensure!(caps.is_none_or(|c| c.exec), "Device does not host command execution");
                        paxri_terminal::open(session.clone(), size, invocation).await
                    }
                    Command::StartPipe { invocation, .. } => {
                        ensure!(caps.is_none_or(|c| c.exec), "Device does not support piped commands");
                        paxri_terminal::start_pipe(session.clone(), invocation).await
                    }
                    _ => unreachable!(),
                };
                if result.as_ref().is_err_and(|e| e.is::<tokio::time::error::Elapsed>()) {
                    self.transport.start_connection_probe(&session);
                }
                return Ok(Reply::Framed(Box::new(result?)));
            }
            Command::ListForwards => {
                let mut status = self.status(access);
                let mut tasks = JoinSet::new();
                for peer in status.peers.keys().filter(|id| status.peer_online(id) && status.peer_supports_forward_rules(id)) {
                    let Ok(session) = transport.online_session(peer) else { continue };
                    let transport = self.transport.clone();
                    let peer = peer.clone();
                    tasks.spawn(async move {
                        let rules = paxri_control::forwarding::query(&*transport, &peer, session, PeerForward::List).await;
                        (peer, rules)
                    });
                }
                let mut directory = paxri_control::ForwardDirectory::default();
                while let Some(result) = tasks.join_next().await {
                    let (peer, rules) = result?;
                    match rules {
                        Ok(rules) => { directory.rules.insert(peer, rules); }
                        Err(e) => { directory.errors.insert(peer, format!("{e:#}")); }
                    }
                }
                status.peer_forwards = Some(directory);
                return Ok(Reply::Status(Box::new(status)));
            }
            Command::ManagePeerForward { owner, action } => {
                let id = id(&owner)?;
                let session = transport.online_session(&id)?;
                if let Some(protocol) = action.requested_protocol() {
                    transport.require_forward_protocol(&session, protocol).await?;
                }
                if matches!(action, PeerForward::Create { paused: true, .. }) {
                    transport.require_paused_forward_creation(&session).await?;
                }
                paxri_control::forwarding::query(transport, &id, session, action).await?;
            }
            _ => bail!("Unsupported Android gateway operation. Use the Paxri app to manage this device."),
        }
        Ok(Reply::Status(Box::new(self.status(access))))
    }
}

/// Only the link lives in writable app storage. The executable stays in the APK's
/// extracted native library directory, whose location may change after an update.
#[cfg(unix)]
#[derive(Clone)]
pub struct ShellTools {
    pub socket: std::path::PathBuf,
    bin: std::path::PathBuf,
}

#[cfg(unix)]
impl ShellTools {
    pub fn install(files: &Path, native: &Path) -> Result<Self> {
        use std::{fs, os::unix::fs::{DirBuilderExt, symlink}};
        let executable = native.join("libpaxri_cli.so");
        ensure!(executable.is_file(), "Missing {}", executable.display());
        let dir = files.join("cli");
        let bin = dir.join("bin");
        fs::DirBuilder::new().mode(0o700).recursive(true).create(&bin)?;
        let link = bin.join("paxri");
        if fs::read_link(&link).ok().as_ref() != Some(&executable) {
            let pending = bin.join(".paxri-link");
            if let Err(e) = fs::remove_file(&pending) && e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
            symlink(executable, &pending)?;
            fs::rename(pending, link)?;
        }
        Ok(Self { bin, socket: dir.join("gateway.sock") })
    }

    pub fn configure(&self, command: &mut paxri_terminal::pty::CommandBuilder) {
        let mut path = self.bin.clone().into_os_string();
        if let Some(inherited) = command.get_env("PATH").filter(|s| !s.is_empty()) {
            path.push(":");
            path.push(inherited);
        } else {
            path.push(":/system/bin");
        }
        command.env("PATH", path);
        command.env("PAXRI_IPC", &self.socket);
    }
}

#[cfg(all(test, unix))]
mod tests;
