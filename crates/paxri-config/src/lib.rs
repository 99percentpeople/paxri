use std::collections::BTreeMap;
use std::net::SocketAddr;

use serde::{Deserialize, Serialize};
use url::Host;
pub use url::Url;

pub mod file;
pub mod gui;
pub mod keybar;
pub mod limits;
pub mod shell;
pub mod shortcuts;
pub mod peer_id;
pub mod permissions;
mod ports;
pub use ports::{ListenPorts, TargetPorts, resolve_forward_ports};
pub mod startup;
pub mod turn;
pub mod nodes;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub version: u32,
    pub device_name: Option<String>,
    #[serde(default)]
    pub pending_unpairs: BTreeMap<String, PendingUnpair>,
    #[serde(default)]
    pub gui: gui::GuiSettings,
    #[serde(default)]
    pub gateway: startup::GatewaySettings,
    #[serde(default, rename = "network", alias = "native")]
    pub native: Native,
    #[serde(default)]
    pub peers: BTreeMap<String, Peer>,
    #[serde(default)]
    pub permissions: permissions::Permissions,
    #[serde(default)]
    pub forwards: BTreeMap<String, Forward>,
}

impl Config {
    pub fn is_paired(&self, endpoint_id: &str) -> bool {
        self.peers
            .values()
            .any(|peer| peer.endpoint_id.eq_ignore_ascii_case(endpoint_id))
    }

    pub fn resolve_peer(&self, selector: &str) -> anyhow::Result<(&String, &Peer)> {
        self.resolve_peer_with_info(selector, &BTreeMap::new())
    }

    pub fn resolve_peer_with_info(
        &self,
        selector: &str,
        live: &BTreeMap<String, DeviceInfo>,
    ) -> anyhow::Result<(&String, &Peer)> {
        peer_id::resolve_with_names(&self.peers, selector, |peer| &peer.endpoint_id, |_, peer| {
            live.get(&peer.endpoint_id.to_ascii_lowercase())
                .and_then(|info| info.device_name.as_deref())
                .or(peer.device_name.as_deref()) == Some(selector)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Native {
    pub upnp: bool,
    pub relay_url: Option<Url>,
    /// The saved list is exposed separately over IPC for clients with a strict Native schema.
    #[serde(default, skip_serializing)]
    pub relay_urls: Option<Vec<Url>>,
    #[serde(default, skip_serializing)]
    pub directory_urls: Option<Vec<Url>>,
    /// Allow measured non-VPN paths alongside normal system routing.
    /// Older IPC readers use a strict schema. Keep their field name on the wire.
    #[serde(default, rename(serialize = "lan_port_mapping"), alias = "lan_port_mapping")]
    pub allow_proxy_bypass: bool,
    /// IPC exposes this in a separate status field for older clients with a strict Native schema.
    #[serde(default, skip_serializing)]
    pub allow_multi_interface: bool,
    /// IPC exposes this in a separate status field for older clients with a strict Native schema.
    #[serde(default, skip_serializing)]
    pub turn: turn::TurnSettings,
}

impl Default for Native {
    fn default() -> Self {
        Self {
            upnp: true,
            relay_url: None,
            relay_urls: None,
            directory_urls: None,
            allow_proxy_bypass: false,
            allow_multi_interface: false,
            turn: Default::default(),
        }
    }
}

impl Native {
    pub fn transport_changed(&self, other: &Self) -> bool {
        self.upnp != other.upnp
            || self.allow_proxy_bypass != other.allow_proxy_bypass
            || self.allow_multi_interface != other.allow_multi_interface
            || self.configured_relays() != other.configured_relays()
            || self.turn != other.turn
    }

    /// None follows iroh's defaults. An explicit empty list disables native relays.
    pub fn configured_relays(&self) -> Option<&[Url]> {
        self.relay_urls.as_deref().or_else(|| self.relay_url.as_ref().map(std::slice::from_ref))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeChange {
    Upnp(bool),
    #[serde(alias = "lan_port_mapping")]
    AllowProxyBypass(bool),
    AllowMultiInterface(bool),
    /// None restores automatic public relay selection.
    RelayUrl(Option<String>),
    RelayUrls { expected: Option<Vec<Url>>, urls: Option<Vec<Url>> },
    NodeUrls { list: nodes::NodeList, expected: Option<Vec<Url>>, urls: Option<Vec<Url>> },
    TurnEnabled(bool),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingUnpair {
    pub name: String,
    pub ticket: String,
    pub request_id: String,
    pub pairing_id: Option<String>,
    /// Absolute local deadline in Unix milliseconds.
    pub expires_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<permissions::Overrides>,
    pub endpoint_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<DevicePlatform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<DeviceCapabilities>,
    /// Last name advertised by the paired endpoint, including while it is offline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    /// Unix milliseconds of the last pairing or connection state transition observed locally.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status_change_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DevicePlatform {
    Android,
    Windows,
    Linux,
    MacOs,
    Web,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Services this endpoint hosts for an authenticated peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct DeviceCapabilities {
    pub shell: bool,
    pub managed_terminals: bool,
    /// Supports listing host shells and selecting one when creating a managed terminal.
    pub shell_selection: bool,
    /// The managed terminal stream can acknowledge a probe without writing to the PTY.
    pub terminal_heartbeat: bool,
    /// Supports X11 and SSH agent forwarding and reports the shell's original endpoints.
    pub terminal_forwarding: bool,
    pub exec: bool,
    /// None for older peers that did not advertise rule management.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward_rules: Option<bool>,
    /// Accepts creation of gateway-owned rules scoped to the authenticated pairing.
    pub create_forward_rules: bool,
    /// Can save a new rule without starting its listener.
    pub create_paused_forwards: bool,
    /// Accepts UDP forwarding targets and reverse UDP listeners.
    pub udp_forwarding: bool,
    /// Accepts rules and reverse listeners combining TCP and UDP on one port.
    pub dual_forwarding: bool,
    /// Accepts port lists and ranges when creating or editing a stored rule.
    pub multi_port_forwards: bool,
    /// Negotiates a passive, load-driven auxiliary connection for eligible data streams.
    pub bulk_paths: bool,
    /// Can negotiate a private TURN candidate on an admitted session.
    pub turn_paths: bool,
    /// Legacy peer-issued credentials. Directory-based clients advertise this as false.
    pub turn_issuer: bool,
    /// Can acquire its own credentials for a TURN allocation.
    pub turn_local: bool,
    /// Exchanges fresh relay measurements on the authenticated admission.
    pub relay_rtts: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct DeviceInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    pub platform: DevicePlatform,
    pub capabilities: DeviceCapabilities,
}

impl DevicePlatform {
    /// Gateways predating capability exchange hosted terminals on these systems.
    pub fn supports_shell(self, capabilities: Option<DeviceCapabilities>) -> bool {
        capabilities.map_or(matches!(self, Self::Windows | Self::Linux | Self::MacOs), |c| c.shell)
    }

    pub fn supports_forward_rules(self, capabilities: Option<DeviceCapabilities>) -> bool {
        capabilities.and_then(|c| c.forward_rules)
            .unwrap_or(!matches!(self, Self::Android | Self::Web))
    }

    pub fn current() -> Self {
        match std::env::consts::OS {
            "android" => Self::Android,
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "macos" => Self::MacOs,
            "unknown" | "emscripten" if cfg!(target_family = "wasm") => Self::Web,
            _ => Self::Unknown,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Android => "Android",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
            Self::MacOs => "macOS",
            Self::Web => "Web",
            Self::Unknown => "Unknown",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Android => "android",
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::Web => "web",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Local,
    Remote,
}

impl Direction {
    pub fn opposite(self) -> Self {
        match self {
            Self::Local => Self::Remote,
            Self::Remote => Self::Local,
        }
    }
}

/// A single listening socket or data stream always has one transport protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SocketProtocol { Tcp, Udp }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForwardProtocol {
    #[default]
    Tcp,
    Udp,
    Both,
}

impl ForwardProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
            Self::Both => "both",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
            Self::Both => "TCP + UDP",
        }
    }

    pub fn sockets(self) -> &'static [SocketProtocol] {
        match self {
            Self::Tcp => &[SocketProtocol::Tcp],
            Self::Udp => &[SocketProtocol::Udp],
            Self::Both => &[SocketProtocol::Tcp, SocketProtocol::Udp],
        }
    }

    pub fn supported_by(self, udp_forwarding: bool, dual_forwarding: bool) -> bool {
        match self {
            Self::Tcp => true,
            Self::Udp => udp_forwarding,
            Self::Both => udp_forwarding && dual_forwarding,
        }
    }

    pub fn is_tcp(&self) -> bool {
        *self == Self::Tcp
    }
}

impl std::str::FromStr for ForwardProtocol {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "tcp" => Ok(Self::Tcp),
            "udp" => Ok(Self::Udp),
            "both" => Ok(Self::Both),
            _ => Err("Choose tcp, udp or both".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forward {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub listen: ListenPorts,
    pub peer: String,
    #[serde(default)]
    pub direction: Direction,
    /// Omitted in legacy TCP rules. An edit that omits this field keeps the stored protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ForwardProtocol>,
    pub target: TargetPorts,
}

impl Forward {
    pub fn protocol(&self) -> ForwardProtocol {
        self.protocol.unwrap_or_default()
    }

    /// A local listener opens ordinary TCP and UDP data streams on the target.
    pub fn peer_protocol(&self) -> ForwardProtocol {
        match (self.direction, self.protocol()) {
            (Direction::Local, ForwardProtocol::Both) => ForwardProtocol::Udp,
            (_, protocol) => protocol,
        }
    }
}

/// A bare port in a port rule means IPv4 loopback. Explicit IPs keep their scope.
pub fn listen_address(input: &str) -> Result<SocketAddr, String> {
    if let Ok(port) = input.parse::<u16>() {
        return Ok(([127, 0, 0, 1], port).into());
    }
    input
        .parse()
        .map_err(|_| format!("Invalid listen address {input:?}. Enter an IP and port."))
}

pub use forward_target as tcp_target;

pub fn forward_target(input: &str) -> Result<String, String> {
    if let Ok(port @ 1..) = input.parse::<u16>() {
        return Ok(format!("127.0.0.1:{port}"));
    }
    if valid_target(input) {
        return Ok(input
            .parse::<SocketAddr>()
            .map_or_else(|_| input.to_owned(), |a| a.to_string()));
    }
    Err(format!(
        "Invalid target {input:?}. Enter a host and port."
    ))
}

pub fn parse(input: &str) -> Result<Config, String> {
    let mut config: Config = toml::from_str(input).map_err(|e| format!("{e}"))?;
    config.gui.validate()?;
    config.gateway.limits.validate()?;
    if config.version != 1 {
        return Err(format!(
            "unsupported configuration version {}",
            config.version
        ));
    }
    if let Some(name) = &config.device_name
        && (name.trim().is_empty() || name.chars().any(char::is_control))
    {
        return Err("device_name requires a non-empty, single-line name".into());
    }
    if let Some(relay) = &config.native.relay_url
        && let Err(error) = check_relay_url(relay)
    {
        return Err(format!("network.relay_url {error}"));
    }
    if let Some(urls) = &config.native.relay_urls {
        if config.native.relay_url.is_some() {
            return Err("Use only one of network.relay_urls and network.relay_url".into());
        }
        nodes::NodeList::Relays.validate(urls).map_err(|e| format!("network.relay_urls: {e}"))?;
    }
    if let Some(urls) = &config.native.directory_urls { nodes::NodeList::Sources.validate(urls)?; }
    config.native.turn.validate()?;
    for (name, peer) in &config.peers {
        if peer.endpoint_id.len() != 64 || !peer.endpoint_id.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(format!("peers.{name}.endpoint_id requires 64 hex digits"));
        }
    }
    // A second alias must never bypass a device restriction. Resolve an explicit
    // grant onto all aliases in memory without rewriting the user's tables.
    let mut grants = BTreeMap::new();
    for peer in config.peers.values() {
        if let Some(grant) = peer.permissions
            && let Some(previous) = grants.insert(peer.endpoint_id.to_ascii_lowercase(), grant)
            && previous != grant
        {
            return Err("Conflicting permissions for aliases of the same device".into());
        }
    }
    for peer in config.peers.values_mut() {
        peer.permissions = grants.get(&peer.endpoint_id.to_ascii_lowercase()).copied();
    }
    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    enum ListenHost {
        Local,
        Remote(String),
    }
    let mut seen_ports = std::collections::BTreeSet::new();
    for (id, forward) in &config.forwards {
        if let Some(name) = &forward.name
            && (name.trim().is_empty() || name.len() > 128 || name.chars().any(char::is_control))
        {
            return Err(format!(
                "forwards.{id}.name requires a non-empty, single-line name"
            ));
        }
        let Some(peer) = config.peers.get(&forward.peer) else {
            return Err(format!(
                "forwards.{id} refers to unknown peer {}",
                forward.peer
            ));
        };
        forward.listen.check_target(&forward.target).map_err(|e| format!("forwards.{id}: {e}"))?;
        let host = match forward.direction {
            Direction::Local => ListenHost::Local,
            Direction::Remote => ListenHost::Remote(peer.endpoint_id.to_ascii_lowercase()),
        };
        for port in forward.listen.iter().map(SocketAddr::port).filter(|&port| port != 0) {
            if forward.protocol().sockets().iter().any(|&protocol| !seen_ports.insert((host.clone(), protocol, port))) {
                return Err(match forward.direction {
                    Direction::Local => format!(
                        "forwards.{id}: listen port {port} is already used on this device"
                    ),
                    Direction::Remote => format!(
                        "forwards.{id}: listen port {port} is already forwarded on {}",
                        forward.peer
                    ),
                });
            }
        }
    }
    Ok(config)
}

/// A custom relay must be an HTTP(S) URL with a host, on every client.
pub fn validate_relay_url(url: &str) -> Result<Url, String> {
    let relay: Url = url
        .parse()
        .map_err(|_| format!("Relay URL {url:?} is not a valid URL"))?;
    check_relay_url(&relay).map_err(|error| format!("Relay URL {error}"))?;
    Ok(relay)
}

fn check_relay_url(relay: &Url) -> Result<(), String> {
    if !matches!(relay.scheme(), "http" | "https") || relay.host().is_none() {
        return Err("requires an HTTP(S) URL with a host".into());
    }
    Ok(())
}

/// DNS names with and without a final root dot identify the same relay.
pub fn relay_url_key(url: &Url) -> Url {
    let mut key = url.clone();
    if let Some(host) = url.domain().and_then(|h| h.strip_suffix('.')) {
        let _ = key.set_host(Some(host));
    }
    key
}

fn valid_target(target: &str) -> bool {
    let Some((host, port)) = target.rsplit_once(':') else {
        return false;
    };
    Host::parse(host).is_ok() && port.parse::<u16>().is_ok_and(|port| port > 0)
}
