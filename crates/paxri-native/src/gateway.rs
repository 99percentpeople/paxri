//! iroh adapter for paired, multiplexed gateway sessions.
use anyhow::{Context, Result, ensure};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, protocol::Router};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, RwLock},
};
use tokio::sync::{mpsc, watch};
use paxri_config::{Config, DeviceCapabilities, DeviceInfo, DevicePlatform};
use paxri_core::{
    PeerSession, Transport,
    request::{QueryLimits, QueryTransport},
    session::{IncomingStream, PROTOCOL},
};

use crate::EndpointTicket;
pub type PeerDeviceInfo = BTreeMap<String, DeviceInfo>;
mod addresses;
mod paths;
mod telemetry;
mod device_info;
pub(crate) mod aux_relay;
pub(crate) mod direct;
mod connections;
mod presence;
mod lan_mapping;
pub(crate) mod egress;
mod turn;
pub use lan_mapping::LanMapping;
pub mod pairing;
pub mod unpair;
pub use connections::{NativeSession, NativeStream};
pub use paxri_core::connection::ConnectionPhase;

pub fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(paxri_core::tuning::GATEWAY_WORKER_THREADS)
        .enable_all()
        .build()
}

fn stale_relay_datagram(queued_at: std::time::Instant, now: std::time::Instant, has_newer: bool) -> bool {
    has_newer && now.saturating_duration_since(queued_at) > paxri_core::tuning::relay::MAX_OUTBOUND_SOJOURN
}

pub struct NativeTransport {
    endpoint: Endpoint,
    pub directory: crate::directory::Directory,
    relay_status: watch::Sender<Vec<paxri_core::connection::RelayNodeStatus>>,
    turn_probes: watch::Sender<paxri_core::connection::TurnProbes>,
    connections: Arc<connections::Connections>,
    presence_refresh: tokio::sync::Notify,
    query_limits: QueryLimits,
    peers: RwLock<BTreeMap<String, EndpointAddr>>,
    config: watch::Sender<Arc<Config>>,
}

impl Transport for NativeTransport {
    type Session = NativeSession;
    async fn session(&self, peer: &str) -> Result<NativeSession> {
        let address = self
            .peers
            .read()
            .expect("peer map")
            .get(peer)
            .cloned()
            .context("unknown peer")?;
        self.connections.get(&self.endpoint, address).await
    }
}
impl QueryTransport for NativeTransport {
    fn query_limits(&self) -> &QueryLimits {
        &self.query_limits
    }

    fn online_by_id(&self, peer_id: &str) -> Result<NativeSession> {
        ensure!(self.config.borrow().is_paired(peer_id), "Device is no longer paired");
        self.connections.live(peer_id.parse()?).context("Device is offline")
    }
}

impl NativeTransport {
    pub fn network_log(&self) -> watch::Receiver<std::collections::VecDeque<paxri_core::network_log::NetworkEvent>> {
        self.connections.journal.subscribe()
    }

    pub fn online_session(&self, peer: &str) -> Result<NativeSession> {
        let peers = self.peers.read().expect("peer map");
        let address = peers.get(peer).context("unknown peer")?;
        self.connections.live(address.id)
            .with_context(|| format!("{peer} is offline"))
    }

    /// Dial a peer once without transitioning its visible phase to `Initializing`.
    pub async fn probe_session(&self, peer: &str) -> Result<NativeSession> {
        let address = self
            .peers
            .read()
            .expect("peer map")
            .get(peer)
            .cloned()
            .context("unknown peer")?;
        self.connections.probe(&self.endpoint, address).await
    }

    pub fn live_sessions(&self) -> Vec<(String, NativeSession)> {
        self.peers
            .read()
            .expect("peer map")
            .iter()
            .filter_map(|(name, dest)| {
                self.connections
                    .live(dest.id)
                    .map(|session| (name.clone(), session))
            })
            .collect()
    }

    pub fn connection_phase(&self, peer: &str) -> ConnectionPhase {
        self.peers
            .read()
            .expect("peer map")
            .get(peer)
            .map_or(ConnectionPhase::Disconnected, |dest| {
                self.connections.phase(dest.id)
            })
    }

    pub fn connection_phases(&self) -> BTreeMap<String, ConnectionPhase> {
        self.peers
            .read()
            .expect("peer map")
            .iter()
            .map(|(name, dest)| (name.clone(), self.connections.phase(dest.id)))
            .collect()
    }

    pub fn connection_states(&self) -> BTreeMap<String, (ConnectionPhase, Option<u64>)> {
        self.peers
            .read()
            .expect("peer map")
            .iter()
            .map(|(name, dest)| (name.clone(), self.connections.state_snapshot(dest.id)))
            .collect()
    }

    pub fn subscribe_phase_changes(&self) -> watch::Receiver<u64> {
        self.connections.phase_events.subscribe()
    }

    /// Retire a specific unresponsive connection immediately, moving the peer slot through
    /// stopping to disconnected and notifying presence watchers synchronously.
    pub fn retire_session(&self, peer: &str, session: &NativeSession) -> bool {
        let Some(id) = self.peers.read().expect("peer map").get(peer).map(|dest| dest.id) else {
            return false;
        };
        self.connections.retire(id, session)
    }

    pub async fn reconnect_peer(&self, peer: &str) -> Result<NativeSession> {
        let address = self
            .peers
            .read()
            .expect("peer map")
            .get(peer)
            .cloned()
            .context("unknown peer")?;
        let session = self.connections.reconnect(&self.endpoint, address).await?;
        paxri_core::peer_platform(self, peer).await?;
        Ok(session)
    }

    pub fn endpoint_online(&self, id: &str) -> bool {
        id.parse().ok().is_some_and(|id| self.connections.live(id).is_some())
    }

    pub fn subscribe_peer_changes(&self) -> watch::Receiver<BTreeMap<String, i64>> {
        self.connections.changes.subscribe()
    }

    pub fn connections(&self) -> BTreeMap<String, Vec<paxri_core::connection::PeerConnection>> {
        let live = self.connections.snapshot();
        self.peers
            .read()
            .expect("peer map")
            .iter()
            .map(|(name, dest)| {
                (
                    name.clone(),
                    live.get(&dest.id).cloned().unwrap_or_default(),
                )
            })
            .collect()
    }

    pub fn set_peer(&self, name: String, ticket: EndpointTicket) {
        self.peers
            .write()
            .expect("peer map")
            .insert(name, ticket.into());
    }

    pub fn peer_ticket(&self, name: &str) -> Result<EndpointTicket> {
        let mut addr = self.peers.read().expect("peer map").get(name).cloned().context("Unknown device address")?;
        if let Some(session) = self.connections.live(addr.id) {
            session.add_paths(&mut addr);
        }
        Ok(EndpointTicket::new(addr))
    }

    /// Called after publishing the configuration without this identity.
    pub fn forget_peer(&self, id: EndpointId) {
        self.peers.write().expect("peer map").retain(|_, address| address.id != id);
        self.connections.forget(id);
    }

    /// Derive the bearer token from the issuer's identity and the exact saved invitation.
    pub fn invitation_token(&self, record: &paxri_config::file::InvitationRecord) -> String {
        let message = format!("paxri/invitation/1\n{}\n{}\n{}", record.ticket, record.expires_at_ms, record.nonce);
        let signature = self.endpoint.secret_key().sign(message.as_bytes());
        signature.to_bytes()[..16].iter().map(|b| format!("{b:02x}")).collect()
    }

    pub async fn prefer_home_relay(&self, direct_only: bool) {
        crate::prefer_home_relay(&self.endpoint, direct_only).await;
    }

    pub async fn initial_pairing_ticket(&self, direct_only: bool) -> Result<EndpointTicket> {
        crate::ticket(&self.endpoint, direct_only).await
    }

    pub fn local_capabilities(&self) -> DeviceCapabilities {
        self.connections.local_info.borrow().capabilities
    }

    pub fn set_capabilities(&self, mut capabilities: DeviceCapabilities) {
        self.connections.local_info.send_if_modified(|info| {
            capabilities.turn_paths = info.capabilities.turn_paths;
            capabilities.turn_issuer = info.capabilities.turn_issuer;
            capabilities.turn_local = info.capabilities.turn_local;
            capabilities.relay_rtts = info.capabilities.relay_rtts;
            capabilities.bulk_paths = info.capabilities.bulk_paths;
            if info.capabilities == capabilities { return false; }
            info.capabilities = capabilities;
            true
        });
    }

    pub fn set_device_name(&self, name: String) {
        self.connections.local_info.send_if_modified(|info| {
            if info.device_name.as_ref() == Some(&name) {
                return false;
            }
            info.device_name = Some(name);
            true
        });
    }

    pub fn subscribe_device_info(&self) -> watch::Receiver<PeerDeviceInfo> {
        self.connections.peer_info.subscribe()
    }

    /// Capability exchange follows connection admission.
    async fn forward_capabilities(&self, session: &impl PeerSession) -> Result<DeviceCapabilities> {
        let id = session.peer_id();
        let mut info = self.subscribe_device_info();
        let advertised = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            info.wait_for(|peers| peers.contains_key(&id)),
        ).await.context("Peer did not advertise forwarding capabilities")??;
        Ok(advertised[&id].capabilities)
    }

    pub async fn require_multi_port_forwards(&self, session: &impl PeerSession) -> Result<()> {
        ensure!(self.forward_capabilities(session).await?.multi_port_forwards,
            "Update the gateway that stores the rule to use port lists and ranges");
        Ok(())
    }

    pub async fn require_paused_forward_creation(&self, session: &impl PeerSession) -> Result<()> {
        ensure!(self.forward_capabilities(session).await?.create_paused_forwards,
            "Update the destination gateway to move a paused forwarding rule");
        Ok(())
    }

    pub async fn require_forward_protocol(&self, session: &impl PeerSession, protocol: paxri_config::ForwardProtocol) -> Result<()> {
        if protocol.is_tcp() { return Ok(()); }
        let caps = self.forward_capabilities(session).await?;
        ensure!(protocol.supported_by(caps.udp_forwarding, caps.dual_forwarding), "Peer does not support {} forwarding", protocol.label());
        Ok(())
    }

    pub fn remember_contact(&self, peer: &pairing::Contact) {
        // An established session may already have supplied a newer snapshot.
        self.connections.peer_info.send_if_modified(|known| {
            let std::collections::btree_map::Entry::Vacant(entry) =
                known.entry(peer.id().to_string())
            else {
                return false;
            };
            let device_name = Some(peer.name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned);
            entry.insert(DeviceInfo {
                device_name,
                platform: peer.platform,
                capabilities: peer.capabilities,
            });
            true
        });
    }

    pub fn contact(&self, name: String) -> pairing::Contact {
        pairing::Contact {
            name,
            ticket: EndpointTicket::new(self.endpoint.addr()),
            platform: DevicePlatform::current(),
            capabilities: self.connections.local_info.borrow().capabilities,
        }
    }

    pub fn update_config(&self, config: Arc<Config>) {
        self.config.send_replace(config);
    }
    pub fn subscribe_config(&self) -> watch::Receiver<Arc<Config>> {
        self.config.subscribe()
    }
    pub fn id(&self) -> String {
        self.endpoint.id().to_string()
    }
    pub fn subscribe_relays(&self) -> watch::Receiver<Vec<paxri_core::connection::RelayNodeStatus>> {
        self.relay_status.subscribe()
    }
    pub fn subscribe_turn_probes(&self) -> watch::Receiver<paxri_core::connection::TurnProbes> {
        self.turn_probes.subscribe()
    }
    pub fn current_ticket(&self) -> EndpointTicket {
        use iroh::Watcher;
        EndpointTicket::new(crate::ticket_addresses(&self.endpoint).get())
    }
}

/// Resolve the recorded ticket only after checking its key against the paired identity.
pub fn peer_ticket(name: &str, peer: &paxri_config::Peer) -> Result<EndpointTicket> {
    let id: EndpointId = peer.endpoint_id.parse().with_context(|| format!("public key for {name}"))?;
    let Some(text) = &peer.ticket else {
        return Ok(EndpointTicket::new(EndpointAddr::new(id)));
    };
    let ticket: EndpointTicket = text.parse().with_context(|| format!("ticket for {name}"))?;
    ensure!(ticket.endpoint_addr().id == id, "ticket does not match peer {name}");
    Ok(ticket)
}

fn configured_peers(config: &Config, no_relay: bool) -> Result<BTreeMap<String, EndpointAddr>> {
    let mut peers = BTreeMap::new();
    let configured_relays = config.native.configured_relays();
    for (name, peer) in &config.peers {
        let mut address: EndpointAddr = peer_ticket(name, peer)?.into();
        if peer.ticket.is_none() {
            if no_relay || configured_relays == Some(&[]) {
                ensure!(
                    !config.forwards.values().any(|rule| rule.peer == *name),
                    "direct-only forwarding to {name} requires a peer ticket"
                );
            } else if let Some(urls) = configured_relays {
                for url in urls {
                    address = address.with_relay_url(url.clone().into());
                }
            }
        }
        peers.insert(name.clone(), address);
    }
    Ok(peers)
}

pub async fn start(
    key: SecretKey,
    profile: &Path,
    config: Arc<Config>,
    no_relay: bool,
    mut capabilities: DeviceCapabilities,
    incoming: mpsc::Sender<pairing::Incoming>,
    streams: mpsc::Sender<IncomingStream<NativeSession>>,
    peer_addresses: mpsc::Sender<EndpointTicket>,
) -> Result<(NativeTransport, Router, Option<LanMapping>)> {
    let configured_relays = config.native.configured_relays();
    let peers = configured_peers(&config, no_relay)?;
    // Reusing the LAN socket port also keeps a router mapping useful across gateway restarts.
    let saved = {
        let path = profile.to_owned();
        tokio::task::spawn_blocking(move || paxri_config::file::local_address_hint(&path))
            .await??
            .and_then(|text| text.parse::<EndpointTicket>().ok())
            .filter(|ticket| ticket.endpoint_addr().id == key.public())
    };
    let allow_bypass = config.native.allow_proxy_bypass;
    // Both node probes and auxiliary setup use the same physical binding
    // registry. Enabling multi-interface alone does not authorize primary bypass.
    let routes = egress::Routes::configured_for_network(allow_bypass, config.native.allow_multi_interface).await;
    let direct = routes
        .enabled()
        .then(|| direct::DirectUdp::new(routes.clone(), allow_bypass));
    let relays = crate::relay::RelayPool::configured(&config.native, no_relay, routes.clone());
    let aux_relay = aux_relay::AuxRelay::configured(&config.native, relays.as_ref());
    let journal_profile = profile.to_owned();
    let journal = tokio::task::spawn_blocking(move || crate::journal::Journal::open(&journal_profile))
        .await?.unwrap_or_else(|e| {
            log::warn!("Network log unavailable for {}: {e}", profile.display());
            Default::default()
        });
    let directory = crate::directory::Directory::with_journal(profile, config.native.directory_urls.as_deref(), !no_relay, journal);
    let turn = turn::Network::configured(&config.native.turn, no_relay, directory.subscribe(), routes.clone());
    capabilities.turn_paths = turn.is_some();
    capabilities.turn_local = turn.is_some();
    capabilities.turn_issuer = false;
    capabilities.relay_rtts = true;
    capabilities.bulk_paths = config.native.allow_multi_interface;
    let policy = paths::Policy::default();
    let bind = |reuse_saved: bool| -> Result<_> {
        let discovery = crate::Discovery::PublishAndResolve;
        let mut builder = crate::builder(key.clone(), &config.native, discovery, relays.as_ref())
            .path_selector(Arc::new(policy.clone()));
        if let Some(network) = &turn {
            builder = builder.add_custom_transport(Arc::new(network.clone()));
        }
        if let Some(direct) = &direct {
            builder = builder.add_custom_transport(Arc::new(direct.clone()));
        }
        if let Some(aux) = &aux_relay {
            builder = builder.add_custom_transport(Arc::new(aux.clone()));
        }
        if allow_bypass {
            // The roaming controller owns both physical LAN and default-router leases.
            builder = builder.portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
        }
        let saved = saved
            .as_ref()
            .filter(|_| reuse_saved)
            .map(EndpointTicket::endpoint_addr);
        if let Some(v4) = saved.and_then(|a| a.ip_addrs().find(|s| s.is_ipv4())) {
            builder = builder.bind_addr((std::net::Ipv4Addr::UNSPECIFIED, v4.port()))?;
        }
        if let Some(v6) = saved.and_then(|a| a.ip_addrs().find(|s| s.is_ipv6())) {
            builder = builder.bind_addr_with_opts(
                (std::net::Ipv6Addr::UNSPECIFIED, v6.port()),
                iroh::endpoint::BindOpts::default().set_is_required(false),
            )?;
        }
        Ok(builder)
    };
    let endpoint = match bind(true)?.bind().await {
        Ok(endpoint) => endpoint,
        Err(_) if saved.is_some() => bind(false)?.bind().await?,
        Err(e) => return Err(e.into()),
    };
    {
        let path = profile.to_owned();
        let bound = endpoint.bound_sockets().into_iter()
            .fold(EndpointAddr::new(endpoint.id()), |addr, socket| addr.with_ip_addr(socket));
        let hint = EndpointTicket::new(bound).to_string();
        if let Err(err) = tokio::task::spawn_blocking(move || paxri_config::file::save_local_address_hint(&path, hint)).await? {
            log::warn!("Could not save UDP port hint: {err:#}");
        }
    }
    routes.topology().start(endpoint.clone(), routes.clone(), direct.clone(), allow_bypass).await;
    let relay_status = relays.map_or_else(|| watch::Sender::new(Vec::new()), |pool| pool.monitor_directory(endpoint.clone(), configured_relays.is_none().then(|| directory.subscribe())));
    let turn_probes = turn.as_ref().map(|network| network.monitor_probes(endpoint.clone())).unwrap_or_default();
    policy.monitor(endpoint.clone(), relay_status.subscribe(), turn_probes.subscribe());
    let mapping = allow_bypass.then(|| {
        LanMapping::start(
            endpoint.clone(),
            config.native.upnp,
            routes.clone(),
            direct.clone(),
        )
    });
    let allow_multi = config.native.allow_multi_interface;
    let (config, settings) = watch::channel(config);
    let connections = Arc::new(connections::Connections::new(
        endpoint.clone(),
        settings,
        streams,
        peer_addresses,
        DeviceInfo { platform: DevicePlatform::current(), capabilities, device_name: None },
        turn,
        direct,
        aux_relay,
        routes,
        allow_bypass,
        relay_status.subscribe(),
        policy,
        directory.journal.clone(),
    ));
    let mut router_builder = Router::builder(endpoint.clone())
        .accept(pairing::PROTOCOL, pairing::PairingHandler::new(incoming))
        .accept(PROTOCOL, connections.clone());
    if allow_multi {
        router_builder = router_builder.accept(connections::BULK_PROTOCOL, connections.clone());
    }
    let router = router_builder.spawn();
    Ok((
        NativeTransport {
            presence_refresh: Default::default(),
            query_limits: Default::default(),
            endpoint,
            relay_status,
            turn_probes,
            directory,
            connections,
            peers: RwLock::new(peers),
            config,
        },
        router,
        mapping,
    ))
}
