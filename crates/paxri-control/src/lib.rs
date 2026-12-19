//! Versioned local management protocol shared by the gateway, CLI and desktop.
use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
mod endpoint;
#[cfg(test)]
mod tcp_tests;
pub use endpoint::{ControlIo, ControlStream, Endpoint, StreamAcceptor, StreamConnector};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub use paxri_config::{
    DevicePlatform, Direction, Forward, ForwardProtocol, forward_target, listen_address, tcp_target,
};

pub mod forwarding;
pub mod shell_forwarding;
pub use forwarding::{PeerForward, ForwardDirectory};
pub use paxri_config::gui::{GuiChange, GuiSettings};
pub use paxri_files as files;
pub use paxri_terminal as terminal;

const VERSION: u16 = 1;
const LENGTH_BYTES: usize = size_of::<u32>();
const MAX_FRAME: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum Command {
    Status,
    PeerStatus { peer: String, check: bool },
    WatchPeerConnections,
    WatchNetworkLog,
    /// The desktop owns this subscription until its last window closes.
    WatchDesktop,
    ListForwards,
    ManagePeerForward { owner: String, action: PeerForward },
    ReconnectPeer {
        peer: String,
    },
    Shutdown,
    /// Stop only if there are no active incoming or outgoing application streams.
    ShutdownForUpdate,
    RefreshPairingCode,
    PairingInvitation { refresh: bool },
    JoinPairingAndWait { code: String },
    RefreshNodeDirectories,
    CancelPairing,
    Unpair {
        peer: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_id: Option<String>,
    },
    JoinPairing {
        code: String,
    },
    AnswerPairing {
        device_id: String,
        request_id: Option<String>,
        accept: bool,
    },
    SetForward {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_peer: Option<String>,
        enabled: bool,
    },
    CreatePausedForward { rule: Forward },
    SaveForward {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_peer: Option<String>,
        edit: bool,
        #[serde(flatten)]
        rule: Forward,
    },
    RemoveForward {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_peer: Option<String>,
    },
    SetPermission { change: paxri_config::permissions::Change },
    SetDeviceName {
        name: Option<String>,
    },
    SetNative {
        change: paxri_config::NativeChange,
    },
    SetGateway {
        change: paxri_config::startup::GatewayChange,
    },
    SetGui {
        change: GuiChange,
    },
    OpenFiles {
        peer: String,
        download: bool,
    },
    LocalTerminal { action: terminal::managed::Request },
    ManagedTerminal { peer: String, action: terminal::managed::Request },
    ForwardedShell {
        peer: String,
        key: terminal::managed::Key,
        size: terminal::Size,
        shell: String,
        local: shell_forwarding::LocalForwards,
    },
    ForwardedTerminal {
        peer: String,
        key: terminal::managed::Key,
        size: terminal::Size,
        attach: bool,
        local: shell_forwarding::LocalForwards,
    },
    OpenTerminal {
        peer: String,
        size: terminal::Size,
    },
    Exec {
        peer: String,
        size: terminal::Size,
        invocation: terminal::exec::Invocation,
    },
    StartPipe {
        peer: String,
        invocation: terminal::exec::Invocation,
    },
    Connect {
        peer: String,
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_ack: Option<bool>,
    },
}

impl Command {
    pub fn create_forward(rule: Forward, paused: bool) -> Self {
        if paused {
            Self::CreatePausedForward { rule }
        } else {
            Self::SaveForward { id: String::new(), expected_peer: None, edit: false, rule }
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    version: u16,
    /// Older clients cannot decode a combined protocol in a rule directory.
    #[serde(default)]
    pub dual_forwarding: bool,
    /// The client can decode the temporary startup policy in status replies.
    #[serde(default)]
    pub temporary_startup: bool,
    #[serde(flatten)]
    pub command: Command,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForwardStatus {
    #[serde(default)]
    pub protocol: ForwardProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub listen: String,
    pub bound: Option<String>,
    pub peer: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub direction: Direction,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub error: Option<String>,
}

impl ForwardStatus {
    pub fn display_name(&self, id: &str) -> String {
        if let Some(name) = self.name.as_deref().filter(|n| !n.is_empty()) {
            return name.to_owned();
        }
        // Generated rule IDs are 8 lowercase hex digits; fall back to a port label when unnamed.
        if id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            let port = self
                .bound
                .as_deref()
                .unwrap_or(&self.listen)
                .rsplit_once(':')
                .map_or(id, |(_, port)| port);
            return format!("{}-{port}", self.protocol.as_str());
        }
        id.to_owned()
    }

    pub fn enabled(&self) -> bool {
        self.enabled.unwrap_or(self.bound.is_some())
    }

    pub fn state(&self) -> &str {
        if !self.enabled() {
            "Paused"
        } else if let Some(error) = &self.error {
            error
        } else if self.bound.is_some() {
            "Listening"
        } else {
            "Connecting…"
        }
    }

    pub fn route(&self) -> String {
        self.route_for(&self.peer)
    }

    pub fn route_for(&self, peer: &str) -> String {
        let listen = self.bound.as_ref().unwrap_or(&self.listen);
        let dest = &self.target;
        match self.direction {
            Direction::Local => format!("This device / {listen} → {peer} / {dest}"),
            Direction::Remote => format!("{peer} / {listen} → This device / {dest}"),
        }
    }
}

pub const PAIRING_CODE_LIFETIME: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PairingStatus {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_unpairs: Vec<String>,
    pub code: Option<String>,
    /// Local gateway clock, in Unix milliseconds. Present with a time-limited invitation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_expires_at_ms: Option<i64>,
    pub incoming: Vec<PairingPeer>,
    pub outgoing: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PairingPeer {
    pub request_id: String,
    pub name: String,
    pub device_id: String,
    #[serde(default)]
    pub platform: DevicePlatform,
}

/// Local connection observations for a single paired device.
#[derive(Debug, Serialize, Deserialize)]
pub struct PeerStatus {
    pub peer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    pub device_id: String,
    pub platform: DevicePlatform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<paxri_config::DeviceCapabilities>,
    pub state: String,
    #[serde(default)]
    pub phase: ConnectionPhase,
    pub connections: Option<Vec<PeerConnection>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TurnStatus {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probes: Option<paxri_core::connection::TurnProbes>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RelaySettingsStatus {
    /// None follows the default public list, including when it changes after an upgrade.
    pub configured: Option<Vec<paxri_config::Url>>,
    pub nodes: Vec<paxri_core::connection::RelayNodeStatus>,
    #[serde(default)]
    pub directory: Option<paxri_config::nodes::DirectoryStatus>,
    #[serde(default)]
    pub directory_urls: Option<Vec<paxri_config::Url>>,
    #[serde(default)]
    pub turn_urls: Option<Vec<paxri_config::Url>>,
}

/// Older clients reject unknown keys inside gui.terminal.
#[derive(Debug, Serialize, Deserialize)]
pub struct TerminalRatios {
    pub line_height: Option<f32>,
    pub cell_width: Option<f32>,
}

impl TerminalRatios {
    pub fn take_from(gui: &mut GuiSettings) -> Self {
        Self {
            line_height: gui.terminal.line_height_ratio.take(),
            cell_width: gui.terminal.cell_width_ratio.take(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub local_shell: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<paxri_config::permissions::Policy>,
    #[serde(default)]
    pub network_log: bool,
    #[serde(default)]
    pub peer_presence: bool,
    /// The gateway accepts desktop ownership subscriptions.
    #[serde(default)]
    pub desktop_lifetime: bool,
    /// The local gateway accepts a protocol field in forwarding rules.
    #[serde(default)]
    pub udp_forwarding: bool,
    /// The local gateway accepts forwarding rules that listen on both socket types.
    #[serde(default)]
    pub dual_forwarding: bool,
    /// The local gateway understands port ranges and lists in forwarding rules.
    #[serde(default)]
    pub multi_port_forwards: bool,
    /// The local gateway can compare system and bypass routes.
    #[serde(default)]
    pub adaptive_proxy_bypass: bool,
    /// Absent on gateways that predate editable network settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<paxri_config::Native>,
    /// Separate from native because earlier clients reject unknown fields inside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_multi_interface: Option<bool>,
    /// Separate from native because earlier clients reject unknown fields inside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<TurnStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relays: Option<RelaySettingsStatus>,
    #[serde(default)]
    pub network_restart_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_path: Option<PathBuf>,
    #[serde(skip)]
    pub local_endpoint: Option<Endpoint>,
    #[serde(default)]
    pub user_managed: bool,
    #[serde(default)]
    pub startup: paxri_config::startup::Startup,
    /// The transport serving this request (private children also use pipes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_transport: Option<paxri_config::startup::IpcTransport>,
    /// Configured transport on the next resident start. Absent on older gateways.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_ipc_transport: Option<paxri_config::startup::IpcTransport>,
    #[serde(default)]
    pub session_keep_alive: paxri_config::startup::SessionKeepAlive,
    /// Absent on gateways that cannot change their interactive shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_shell: Option<paxri_config::shell::Shell>,
    /// Presence indicates that the host can manage named shell profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_profiles: Option<paxri_config::shell::ShellProfiles>,
    #[serde(default)]
    pub config_path: Option<PathBuf>,
    #[serde(default, deserialize_with = "read_status_gui")]
    pub gui: GuiSettings,
    /// Presence also advertises support for editing the two multipliers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_ratios: Option<TerminalRatios>,
    /// The gateway accepts a single atomic reset of the GUI preferences.
    #[serde(default)]
    pub gui_reset: bool,
    /// Kept outside gui because older readers reject unknown fields there.
    /// Also advertises support for ShutdownForUpdate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates: Option<paxri_config::gui::UpdateSettings>,
    #[serde(default)]
    pub pairing: PairingStatus,
    pub device_id: String,
    #[serde(default)]
    pub computer_name: String,
    #[serde(default)]
    pub device_name: Option<String>,
    pub ticket: String,
    pub peers: BTreeMap<String, String>,
    #[serde(default)]
    pub peer_platforms: BTreeMap<String, DevicePlatform>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_capabilities: BTreeMap<String, paxri_config::DeviceCapabilities>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_device_names: BTreeMap<String, String>,
    /// Absent when connected to an older gateway. An empty list is a known idle peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_connections: Option<BTreeMap<String, Vec<PeerConnection>>>,
    /// Current transport lifecycle phase per peer alias. Absent on older gateways.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_connection_phases: BTreeMap<String, ConnectionPhase>,
    /// Last pairing or Connected/Idle transition by peer alias, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peer_last_status_change_ms: BTreeMap<String, i64>,
    pub forwards: BTreeMap<String, ForwardStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_forwards: Option<ForwardDirectory>,
}

pub use paxri_core::{
    StreamKind,
    connection::{
        ConnectionEvent, ConnectionPhase, ConnectionTraffic, PathKind, PeerConnection,
        TrafficRates, format_bytes, unix_time_ms,
    },
};

// Earlier local gateways include the retired copy switch in status replies.
fn read_status_gui<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<GuiSettings, D::Error> {
    let mut gui = serde_json::Value::deserialize(deserializer)?;
    if let Some(controls) = gui.get_mut("controls").and_then(serde_json::Value::as_object_mut) {
        controls.remove("copy_selection_on_ctrl_c");
    }
    serde_json::from_value(gui).map_err(serde::de::Error::custom)
}

/// Directory key only. A local shell has its own IPC command and never enters peer resolution.
pub const LOCAL_TERMINAL: &str = "@local";

impl Status {
    pub fn gui_settings(&self) -> GuiSettings {
        let mut settings = self.gui.clone();
        settings.updates = self.updates.unwrap_or_default();
        if let Some(ratios) = &self.terminal_ratios {
            settings.terminal.line_height_ratio = ratios.line_height;
            settings.terminal.cell_width_ratio = ratios.cell_width;
        }
        settings
    }

    fn local_terminal(&self) -> Option<Cow<'static, str>> {
        if !self.local_shell { return None; }
        // Aliases are user-defined. Keep an existing "@local" peer addressable.
        let mut key = Cow::Borrowed(LOCAL_TERMINAL);
        while self.peers.contains_key(key.as_ref()) {
            key.to_mut().push('@');
        }
        Some(key)
    }

    pub fn is_local_terminal(&self, peer: &str) -> bool {
        peer.starts_with(LOCAL_TERMINAL) && self.local_terminal().as_deref() == Some(peer)
    }

    pub fn terminal_id(&self, peer: &str) -> Option<&String> {
        if self.is_local_terminal(peer) { Some(&self.device_id) } else { self.peers.get(peer) }
    }

    pub fn terminal_target(&self, peer: &str) -> Option<String> {
        if self.is_local_terminal(peer) { Some(LOCAL_TERMINAL.to_owned()) } else { self.peers.get(peer).cloned() }
    }

    pub fn terminal_hosts(&self) -> impl Iterator<Item = Cow<'_, str>> {
        let paired = self.peers_by_last_change().into_iter().map(|(name, _)| Cow::Borrowed(name.as_str()));
        self.local_terminal().into_iter().chain(paired)
    }

    pub fn terminal_name<'a>(&'a self, peer: &'a str) -> &'a str {
        if self.is_local_terminal(peer) { "This device" } else { self.peer_display_name(peer) }
    }

    pub fn terminal_platform(&self, peer: &str) -> DevicePlatform {
        if self.is_local_terminal(peer) { DevicePlatform::current() } else { self.peer_platform(peer) }
    }

    pub fn can_list_sessions(&self, peer: &str) -> bool {
        self.is_local_terminal(peer) ||
            (self.peer_online(peer) && self.peer_capabilities.get(peer).is_some_and(|c| c.managed_terminals))
    }

    pub fn for_client(mut self, dual_forwarding: bool, temporary_startup: bool) -> Self {
        if self.startup == paxri_config::startup::Startup::Temporary && !temporary_startup {
            self.startup = paxri_config::startup::Startup::Manual;
        }
        if !dual_forwarding {
            forwarding::omit_dual_rules(&mut self.forwards);
            if let Some(directory) = &mut self.peer_forwards {
                for rules in directory.rules.values_mut() { forwarding::omit_dual_rules(rules); }
            }
        }
        self
    }

    pub fn check_multi_port_forwards(&self) -> Result<()> {
        ensure!(self.multi_port_forwards, "Update the local gateway to use port lists and ranges");
        Ok(())
    }

    pub fn check_forward_protocol(&self, protocol: ForwardProtocol) -> Result<()> {
        ensure!(protocol.supported_by(self.udp_forwarding, self.dual_forwarding),
            "Update the local gateway to use {} forwarding", protocol.label());
        Ok(())
    }

    pub fn resolve_peer(&self, selector: &str) -> Result<(&str, &str)> {
        let (name, id) = paxri_config::peer_id::resolve_with_names(
            &self.peers, selector, String::as_str,
            |alias, _| self.peer_display_name(alias) == selector,
        )?;
        Ok((name, id))
    }

    pub fn short_peer_ids(&self) -> BTreeMap<&str, String> {
        paxri_config::peer_id::short_ids(&self.peers)
    }

    pub fn peers_by_last_change(&self) -> Vec<(&String, &String)> {
        let mut peers: Vec<_> = self.peers.iter().collect();
        // Stable sorting keeps aliases in name order for equal or unknown times.
        peers.sort_by_cached_key(|(name, _)| {
            std::cmp::Reverse(self.peer_last_status_change_ms.get(*name).copied())
        });
        peers
    }

    pub fn connections_for(&self, peer: &str) -> Option<&[PeerConnection]> {
        self.peer_connections.as_ref()?.get(peer).map(Vec::as_slice)
    }

    pub fn peer_phase(&self, peer: &str) -> ConnectionPhase {
        if let Some(&phase) = self.peer_connection_phases.get(peer) {
            phase
        } else if self.peer_online(peer) {
            ConnectionPhase::Connected
        } else {
            ConnectionPhase::Disconnected
        }
    }

    pub fn peer_connection_id(&self, peer: &str) -> Option<u64> {
        self.connections_for(peer)?
            .first()
            .and_then(|conn| conn.connection_id)
    }

    pub fn peer_state(&self, peer: &str) -> &'static str {
        if self.connections_for(peer).is_none() {
            return "Unavailable";
        }
        self.peer_phase(peer).label(self.peer_presence)
    }

    pub fn peer_online(&self, peer: &str) -> bool {
        self.connections_for(peer).is_some_and(|paths| !paths.is_empty())
    }

    pub fn peer_platform(&self, peer: &str) -> DevicePlatform {
        self.peer_platforms.get(peer).copied().unwrap_or_default()
    }

    pub fn peer_display_name<'a>(&'a self, alias: &'a str) -> &'a str {
        self.peer_device_names.get(alias).map_or(alias, String::as_str)
    }

    pub fn peer_supports_forward_rules(&self, peer: &str) -> bool {
        self.peer_platform(peer).supports_forward_rules(self.peer_capabilities.get(peer).copied())
    }

    pub fn can_open_shell(&self, peer: &str) -> bool {
        self.is_local_terminal(peer) || self.peer_online(peer) && self.peer_platform(peer).supports_shell(self.peer_capabilities.get(peer).copied())
    }

    pub fn display_name(&self) -> &str {
        self.device_name.as_deref().unwrap_or_else(|| {
            if self.computer_name.is_empty() {
                &self.device_id
            } else {
                &self.computer_name
            }
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Reply<T> {
    version: u16,
    result: Result<T, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    terminal_rejected: bool,
}

impl<T> Reply<T> {
    fn into_result(self, command: &Command) -> Result<T> {
        ensure!(self.version == VERSION, "unsupported management response version");
        self.result.map_err(|message| {
            let terminal = matches!(command, Command::LocalTerminal { .. } | Command::ManagedTerminal { .. } | Command::ForwardedTerminal { .. } | Command::ForwardedShell { .. });
            if terminal && (self.terminal_rejected || message == terminal::managed::SESSION_ENDED) {
                terminal::managed::Rejected::from(message).into()
            } else {
                anyhow::Error::msg(message)
            }
        })
    }
}

async fn read<T: DeserializeOwned>(socket: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let size = socket.read_u32().await? as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&size),
        "invalid management frame length"
    );
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&[0; LENGTH_BYTES]);
    serde_json::to_writer(&mut frame, value)?;
    let size = frame.len() - LENGTH_BYTES;
    ensure!(size <= MAX_FRAME, "management response too large");
    frame[..LENGTH_BYTES].copy_from_slice(&(size as u32).to_be_bytes());
    Ok(frame)
}

async fn write_frame(socket: &mut (impl AsyncWrite + Unpin), frame: &[u8]) -> Result<()> {
    socket.write_all(frame).await?;
    socket.flush().await?;
    Ok(())
}

async fn write<T: Serialize>(socket: &mut (impl AsyncWrite + Unpin), value: &T) -> Result<()> {
    write_frame(socket, &encode_frame(value)?).await
}

/// A pipe can stop accepting input before its launch reply or exit frame
/// reaches the CLI. Only a local disconnect cancels the response immediately.
pub async fn relay_pipe(
    socket: ControlStream,
    stream: impl AsyncRead + AsyncWrite + Unpin,
) -> Result<()> {
    let (mut read, mut write) = tokio::io::split(stream);
    let (mut input, mut output) = tokio::io::split(socket);
    let upload = async {
        let mut buf = vec![0; terminal::MAX_DATA];
        loop {
            let n = input.read(&mut buf).await?;
            if n == 0 {
                return anyhow::Ok(());
            }
            if write_frame(&mut write, &buf[..n]).await.is_err() {
                // The remote process has closed stdin. Bound the wait for its
                // final frames even if the transport never delivers EOF.
                tokio::time::sleep(Duration::from_secs(10)).await;
                anyhow::bail!("Piped command did not finish after closing its input");
            }
        }
    };
    tokio::select! {
        biased;
        result = tokio::io::copy(&mut read, &mut output) => { result?; Ok(()) }
        result = upload => result,
    }
}

/// Closing either endpoint cancels a framed CLI application stream.
pub async fn relay_framed(socket: ControlStream, stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin) -> Result<()> {
    let (mut read, mut write) = tokio::io::split(stream);
    let (mut input, mut output) = tokio::io::split(socket);
    tokio::select! {
        r = tokio::io::copy(&mut input, &mut write) => r?,
        r = tokio::io::copy(&mut read, &mut output) => r?,
    };
    Ok(())
}

pub async fn receive(socket: &mut (impl AsyncRead + Unpin)) -> Result<Command> {
    Ok(receive_request(socket).await?.command)
}

pub async fn receive_request(socket: &mut (impl AsyncRead + Unpin)) -> Result<Request> {
    let req: Request = tokio::time::timeout(DEADLINE, read(socket)).await??;
    ensure!(
        req.version == VERSION,
        "unsupported management protocol {}",
        req.version
    );
    Ok(req)
}

pub async fn respond<T: Serialize>(socket: &mut (impl AsyncWrite + Unpin), result: Result<T>) -> Result<()> {
    let reply = Reply {
        version: VERSION,
        terminal_rejected: result.as_ref().is_err_and(|e| e.is::<terminal::managed::Rejected>()),
        result: result.map_err(|e| format!("{e:#}")),
    };
    tokio::time::timeout(DEADLINE, write(socket, &reply)).await?
}

async fn begin<T: DeserializeOwned>(
    endpoint: &Endpoint,
    command: Command,
    deadline: Duration,
) -> Result<(ControlStream, T)> {
    tokio::time::timeout(deadline, async {
        let mut stream = endpoint.open_stream()
            .await
            .with_context(|| format!("connect to gateway at {endpoint}"))?;
        let reply = handshake(&mut stream, command).await?;
        Ok((stream, reply))
    })
    .await
    .context("gateway request timed out")?
}

/// Exchange the versioned management request before upgrading the byte stream.
pub async fn handshake<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    command: Command,
) -> Result<T> {
    let request = Request { version: VERSION, dual_forwarding: true, temporary_startup: true, command };
    write(stream, &request).await?;
    let reply: Reply<T> = read(stream).await?;
    reply.into_result(&request.command)
}

/// A framed unit reply, used for startup and negotiated TCP delivery.
pub async fn read_ack(stream: &mut (impl AsyncRead + Unpin)) -> Result<()> {
    let reply: Reply<()> = read(stream).await?;
    reply.into_result(&Command::Status)
}

pub async fn pairing_invitation(endpoint: &Endpoint, refresh: bool) -> Result<PairingStatus> {
    let (_, status) = begin(endpoint, Command::PairingInvitation { refresh }, Duration::from_secs(30)).await?;
    Ok(status)
}

pub async fn join_pairing_and_wait(endpoint: &Endpoint, code: String) -> Result<String> {
    let (_, alias) = begin(endpoint, Command::JoinPairingAndWait { code }, Duration::from_secs(150)).await?;
    Ok(alias)
}

pub async fn watch_network_log(endpoint: &Endpoint) -> Result<ControlStream> {
    let (stream, ()) = begin(endpoint, Command::WatchNetworkLog, DEADLINE).await?;
    Ok(stream)
}

pub async fn read_network_log(stream: &mut ControlStream) -> Result<Vec<paxri_core::network_log::NetworkEvent>> {
    read(stream).await
}

pub async fn write_network_log(stream: &mut (impl AsyncWrite + Unpin), rows: &[paxri_core::network_log::NetworkEvent]) -> Result<()> {
    // Even maximally escaped gateway messages fit the IPC frame limit in batches of 128.
    if rows.is_empty() { return write(stream, &rows).await; }
    for batch in rows.chunks(128) { write(stream, &batch).await?; }
    Ok(())
}

pub async fn watch_desktop(endpoint: &Endpoint) -> Result<ControlStream> {
    let (stream, ()) = begin(endpoint, Command::WatchDesktop, DEADLINE).await?;
    Ok(stream)
}

/// The gateway sends a byte on subscription and each time shared peer connections change.
pub async fn watch_peer_connections(endpoint: &Endpoint) -> Result<ControlStream> {
    let (stream, ()) = begin(endpoint, Command::WatchPeerConnections, DEADLINE).await?;
    Ok(stream)
}

pub async fn peer_status(endpoint: &Endpoint, peer: &str, check: bool) -> Result<PeerStatus> {
    let command = Command::PeerStatus { peer: peer.to_owned(), check };
    let deadline = if check { Duration::from_secs(30) } else { DEADLINE };
    let (_, snapshot) = begin(endpoint, command, deadline).await?;
    Ok(snapshot)
}

pub async fn request(endpoint: &Endpoint, command: Command) -> Result<Status> {
    let deadline = match &command {
        Command::ListForwards | Command::ManagePeerForward { action: PeerForward::List, .. } =>
            paxri_core::request::QUERY_TIMEOUT + DEADLINE,
        Command::ReconnectPeer { .. }
        | Command::CancelPairing
        | Command::Unpair { .. }
        | Command::ManagePeerForward { .. } => Duration::from_secs(30),
        _ => DEADLINE,
    };
    // A fresh private profile may still be acquiring its first relay address.
    let deadline = deadline.max(endpoint.status_timeout_floor);
    let (_stream, mut status) = begin::<Status>(endpoint, command, deadline).await?;
    status.ipc_path = endpoint.address().map(ToOwned::to_owned);
    status.local_endpoint = Some(endpoint.clone());
    Ok(status)
}

pub const UPDATE_BUSY: &str = "Finish active sessions and transfers before updating.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateMode {
    IfIdle,
    Confirmed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateShutdown {
    Stopped,
    Busy,
}

/// The gateway acknowledges after closing its listeners and transport.
pub async fn shutdown_for_update(endpoint: &Endpoint, mode: UpdateMode) -> Result<UpdateShutdown> {
    if mode == UpdateMode::Confirmed {
        shutdown(endpoint).await?;
        return Ok(UpdateShutdown::Stopped);
    }
    // A recently closed stream may still hold a permit. Only an explicit
    // busy reply can trigger a retry or a request for confirmation.
    let mut remaining = 10;
    loop {
        match begin::<()>(endpoint, Command::ShutdownForUpdate, Duration::from_secs(35)).await {
            Err(error) if error.to_string() == UPDATE_BUSY => {
                if remaining == 0 {
                    return Ok(UpdateShutdown::Busy);
                }
                remaining -= 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            result => return result.map(|_| UpdateShutdown::Stopped),
        }
    }
}

pub async fn shutdown(endpoint: &Endpoint) -> Result<()> {
    begin::<()>(endpoint, Command::Shutdown, Duration::from_secs(30)).await?;
    Ok(())
}

pub fn is_offline(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    })
}

/// An explicit Connect request receives this in the successful opening reply.
/// Gateways predating negotiation returned a unit (JSON null) here.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct ConnectReady {
    delivery_ack: bool,
}

/// Reply to a successful Connect and return whether to send a delivery trailer.
pub async fn accept_tcp(
    stream: &mut (impl AsyncWrite + Unpin),
    requested: Option<bool>,
    legacy_delivery_ack: bool,
) -> Result<bool> {
    // Clients predating negotiation require a unit opening reply.
    let ready = requested.map(|delivery_ack| ConnectReady { delivery_ack });
    respond(stream, Ok(ready)).await?;
    Ok(requested.unwrap_or(legacy_delivery_ack))
}

pub async fn connect_tcp(
    endpoint: &Endpoint, peer: String, target: String, delivery_ack: bool,
    source: impl AsyncRead + Unpin, destination: impl AsyncWrite + Unpin,
) -> Result<()> {
    let (mut stream, ready) = begin::<Option<ConnectReady>>(
        endpoint,
        Command::Connect { peer, target, delivery_ack: Some(delivery_ack) },
        Duration::from_secs(50),
    ).await?;
    let confirmed = ready.map_or(endpoint.legacy_delivery_ack, |ready| ready.delivery_ack);
    ensure!(!delivery_ack || confirmed, "Gateway does not support TCP delivery confirmation");
    bridge(&mut stream, source, destination).await?;
    if confirmed { read_ack(&mut stream).await?; }
    Ok(())
}

/// Open one logical file stream without blocking on path probing or remote size lookups.
pub async fn file_stream<S: paxri_core::PeerSession>(
    session: &S,
    download: bool,
) -> Result<S::Stream> {
    use paxri_core::session::{FileDirection, StreamRequest};
    let direction = if download {
        FileDirection::Download
    } else {
        FileDirection::Upload
    };
    session.open(StreamRequest::File { direction }).await
}

/// Open a binary file stream and run the same transfer for a CLI or desktop caller.
pub async fn copy_files(
    endpoint: &Endpoint,
    peer: &str,
    copy: files::Copy<'_>,
    options: files::Options,
    require_directory: bool,
    report: &mut files::Report<'_>,
) -> Result<()> {
    let download = matches!(&copy, files::Copy::Download { .. });
    let (socket, ()) = begin(
        endpoint,
        Command::OpenFiles { peer: peer.into(), download },
        Duration::from_secs(50),
    )
    .await?;
    files::copy(socket, copy, options, require_directory, report).await
}

pub async fn list_shells(endpoint: &Endpoint, peer: Option<String>) -> Result<Vec<terminal::managed::ShellChoice>> {
    let action = terminal::managed::Request::ListShells;
    let command = match peer {
        Some(peer) => Command::ManagedTerminal { peer, action },
        None => Command::LocalTerminal { action },
    };
    let (_, shells) = begin(endpoint, command, paxri_core::request::QUERY_TIMEOUT + DEADLINE).await?;
    Ok(shells)
}

pub async fn local_terminal(endpoint: &Endpoint, action: terminal::managed::Request) -> Result<(ControlStream, Vec<terminal::managed::Key>)> {
    begin(endpoint, Command::LocalTerminal { action }, Duration::from_secs(25)).await
}

pub async fn managed_terminal(endpoint: &Endpoint, peer: String, action: terminal::managed::Request) -> Result<(ControlStream, Vec<terminal::managed::Key>)> {
    let deadline = if matches!(action, terminal::managed::Request::List) {
        paxri_core::request::QUERY_TIMEOUT + DEADLINE
    } else {
        Duration::from_secs(25)
    };
    begin(endpoint, Command::ManagedTerminal { peer, action }, deadline).await
}

pub async fn terminal_forwarding_features(endpoint: &Endpoint, peer: String, key: terminal::managed::Key) -> Result<terminal::managed::ForwardingFeatures> {
    let command = Command::ManagedTerminal { peer, action: terminal::managed::Request::Forwarding(key) };
    let (_, features) = begin(endpoint, command, paxri_core::request::QUERY_TIMEOUT + DEADLINE).await?;
    Ok(features)
}

/// Open a native interactive terminal. After the reply, IPC carries terminal frames directly.
pub async fn open_terminal(endpoint: &Endpoint, peer: String, size: terminal::Size) -> Result<ControlStream> {
    open_pty(endpoint, peer, size, None).await
}

pub async fn open_pty(
    endpoint: &Endpoint,
    peer: String,
    size: terminal::Size,
    invocation: Option<terminal::exec::Invocation>,
) -> Result<ControlStream> {
    let size = size.validate()?;
    let command = match invocation {
        Some(invocation) => Command::Exec {
            peer,
            size,
            invocation,
        },
        None => Command::OpenTerminal { peer, size },
    };
    let (socket, ()) = begin(endpoint, command, Duration::from_secs(50)).await?;
    Ok(socket)
}

pub async fn open_pipe(
    endpoint: &Endpoint,
    peer: String,
    invocation: terminal::exec::Invocation,
) -> Result<ControlStream> {
    let (socket, ()) = begin(
        endpoint,
        Command::StartPipe { peer, invocation },
        Duration::from_secs(50),
    )
    .await?;
    Ok(socket)
}

/// Bridge an upgraded IPC connection. A zero-length frame closes one direction,
/// including on Windows named pipes which have no native half-close operation.
pub async fn bridge(
    socket: impl AsyncRead + AsyncWrite + Unpin,
    mut source: impl AsyncRead + Unpin,
    destination: impl AsyncWrite + Unpin,
) -> Result<()> {
    let (mut incoming, mut outgoing) = tokio::io::split(socket);
    let send = async {
        let mut frame = vec![0; LENGTH_BYTES + STREAM_CHUNK];
        loop {
            let size = source.read(&mut frame[LENGTH_BYTES..]).await?;
            frame[..LENGTH_BYTES].copy_from_slice(&(size as u32).to_be_bytes());
            outgoing.write_all(&frame[..LENGTH_BYTES + size]).await?;
            outgoing.flush().await?;
            if size == 0 {
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    tokio::pin!(send);
    {
        let receive = receive_data(&mut incoming, destination);
        tokio::pin!(receive);
        tokio::select! {
            result = &mut send => { result?; return receive.await; },
            result = &mut receive => result?,
        }
    }
    // Detect a disconnected local client even after it has sent its FIN.
    tokio::select! {
        biased;
        result = send => result,
        byte = incoming.read_u8() => anyhow::bail!("IPC closed or sent data after FIN: {byte:?}"),
    }
}

const STREAM_CHUNK: usize = 32 * 1024;

async fn receive_data(
    incoming: &mut (impl AsyncRead + Unpin),
    mut destination: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut buf = vec![0; STREAM_CHUNK];
    loop {
        let size = incoming.read_u32().await? as usize;
        ensure!(size <= STREAM_CHUNK, "invalid stream frame length");
        if size == 0 {
            destination.shutdown().await?;
            return Ok(());
        }
        incoming.read_exact(&mut buf[..size]).await?;
        destination.write_all(&buf[..size]).await?;
        destination.flush().await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipe_preserves_late_response_after_host_stops_reading() -> Result<()> {
        use tokio::io::{duplex, join};
        let (mut cli, socket) = duplex(64);
        let (mut host, response) = duplex(64);
        let (upload, closed) = duplex(64);
        drop(closed);
        cli.write_all(&[0, 0]).await?;
        let relay = tokio::spawn(relay_pipe(Box::new(socket), join(response, upload)));
        tokio::task::yield_now().await;
        let frames = [terminal::READY, terminal::pipe::EXIT, 0, 0, 0, 7];
        host.write_all(&frames).await?;
        host.shutdown().await?;
        let mut received = Vec::new();
        cli.read_to_end(&mut received).await?;
        relay.await??;
        assert_eq!(received, frames);
        Ok(())
    }

    #[tokio::test]
    async fn large_network_replay_and_empty_snapshot_fit_management_frames() -> Result<()> {
        use paxri_core::network_log::{CAPACITY, MAX_MESSAGE_BYTES, EventKind, Level, NetworkEvent};
        let events: Vec<_> = (1..=CAPACITY as u64).map(|seq| NetworkEvent {
            seq, time_ms: 0, connection: None, kind: EventKind::Route, level: Level::Debug,
            message: "\0".repeat(MAX_MESSAGE_BYTES),
        }).collect();
        let mut wire = Vec::new();
        write_network_log(&mut wire, &[]).await?;
        write_network_log(&mut wire, &events).await?;
        let mut input = wire.as_slice();
        assert!(read::<Vec<NetworkEvent>>(&mut input).await?.is_empty());
        let mut next = 1;
        while !input.is_empty() {
            for event in read::<Vec<NetworkEvent>>(&mut input).await? {
                assert_eq!(event.seq, next);
                next += 1;
            }
        }
        assert_eq!(next, CAPACITY as u64 + 1);
        Ok(())
    }

    #[test]
    fn management_frame_limit_counts_only_the_json_payload() -> Result<()> {
        let mut value = "a".repeat(MAX_FRAME - 2); // JSON adds the two quote bytes.
        let frame = encode_frame(&value)?;
        assert_eq!(&frame[..LENGTH_BYTES], &(MAX_FRAME as u32).to_be_bytes());
        assert_eq!(frame.len(), LENGTH_BYTES + MAX_FRAME);
        value.push('a');
        assert!(encode_frame(&value).is_err());
        Ok(())
    }

    #[test]
    fn legacy_missing_shell_reply_is_definitive_only_for_terminal_requests() -> Result<()> {
        let command = Command::ManagedTerminal { peer: "pi".into(), action: terminal::managed::Request::List };
        for (command, message, rejected) in [
            (&command, "Session has ended", true),
            (&command, "Connection lost", false),
            (&Command::Status, "Session has ended", false),
        ] {
            let reply: Reply<()> = serde_json::from_value(serde_json::json!({
                "version": VERSION, "result": { "Err": message }
            }))?;
            let error = reply.into_result(command).unwrap_err();
            assert_eq!(error.is::<terminal::managed::Rejected>(), rejected);
            assert_eq!(error.to_string(), message);
        }
        Ok(())
    }

    #[test]
    fn legacy_status_request_can_read_temporary_profiles() -> Result<()> {
        let old: Request = serde_json::from_value(serde_json::json!({"version": VERSION, "command": "status"}))?;
        let status: Status = serde_json::from_value(serde_json::json!({
            "device_id": "desk", "ticket": "addr", "peers": {}, "forwards": {}, "startup": "temporary",
        }))?;
        assert!(!old.temporary_startup);
        assert_eq!(status.for_client(old.dual_forwarding, old.temporary_startup).startup, paxri_config::startup::Startup::Manual);
        Ok(())
    }

    #[test]
    fn local_shell_has_a_separate_target_even_with_a_matching_alias() -> Result<()> {
        let mut status: Status = serde_json::from_value(serde_json::json!({
            "device_id": "desk", "ticket": "addr", "peers": {"@local": "phone"}, "forwards": {},
        }))?;
        assert_eq!(status.terminal_hosts().collect::<Vec<_>>(), ["@local"]);
        status.local_shell = true;
        let hosts = status.terminal_hosts().collect::<Vec<_>>();
        assert_eq!(hosts, ["@local@", "@local"]);
        assert!(status.can_open_shell(&hosts[0]));
        assert_eq!(status.terminal_target(&hosts[0]).as_deref(), Some(LOCAL_TERMINAL));
        assert_eq!(status.terminal_target(&hosts[1]).as_deref(), Some("phone"));
        assert!(!status.can_open_shell(&hosts[1]));
        Ok(())
    }

    #[test]
    fn terminal_ratios_round_trip_outside_the_strict_gui_object() -> Result<()> {
        let mut status = Status::default();
        status.gui.terminal.line_height_ratio = Some(1.25);
        status.gui.terminal.cell_width_ratio = Some(0.65);
        status.terminal_ratios = Some(TerminalRatios::take_from(&mut status.gui));
        let wire = serde_json::to_value(status)?;
        assert!(wire["gui"]["terminal"].get("line_height_ratio").is_none());
        assert!(wire["gui"]["terminal"].get("cell_width_ratio").is_none());
        let restored: Status = serde_json::from_value(wire)?;
        let terminal = restored.gui_settings().terminal;
        assert_eq!(terminal.line_height_ratio, Some(1.25));
        assert_eq!(terminal.cell_width_ratio, Some(0.65));
        Ok(())
    }

    #[test]
    fn older_gateway_status_preserves_current_terminal_controls() -> Result<()> {
        let status: Status = serde_json::from_value(serde_json::json!({
            "device_id": "desk", "ticket": "addr", "peers": {}, "forwards": {},
            "gui": {"controls": {
                "copy_selection_on_ctrl_c": false,
                "remote_clipboard": false,
                "shortcuts": {"copy": "Ctrl+K"}
            }}
        }))?;
        assert!(!status.gui_reset);
        assert!(status.terminal_ratios.is_none());
        assert!(status.default_shell.is_none());
        assert!(status.shell_profiles.is_none());
        assert_eq!(status.updates, None);
        assert!(!status.gui.controls.remote_clipboard);
        let copy = paxri_config::shortcuts::TerminalAction::Copy;
        assert_eq!(status.gui.controls.shortcut(copy).to_string(), "Ctrl+K");
        Ok(())
    }
}
