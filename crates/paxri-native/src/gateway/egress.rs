//! Measure the system route and available non-VPN routes independently for each destination.
use futures_util::{StreamExt, stream};
use iroh::{EndpointId, TransportAddr, dns::DnsResolver};
mod reachability;
pub(crate) use reachability::Reachability;
use reachability::Observations;
use super::telemetry::{NetworkTelemetry, OsInterface};
#[cfg(not(target_os = "android"))]
use iroh::dns::{FallbackMode, NameserverConfig, SocketBinder};
use iroh_relay::client::{DialInterface, InterfaceWatch, RelayInterfaces};
use paxri_config::Url;
use paxri_core::connection::{EgressRoute, EgressRtts};
#[cfg(not(target_os = "android"))]
use std::num::NonZeroU32;
use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum NetworkTransport {
    Wifi,
    Cellular,
    Ethernet,
    #[default]
    #[serde(other)]
    Other,
}

/// An OS network identity. A link or DNS change invalidates its previous measurements.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
pub(crate) struct Network {
    pub id: u64,
    pub addresses: Vec<IpAddr>,
    pub dns: Vec<IpAddr>,
    #[serde(default)]
    pub transport: NetworkTransport,
    #[serde(default)]
    pub default: bool,
}

impl Network {
    fn same_binding(&self, other: &Self) -> bool {
        self.id == other.id && self.addresses == other.addresses && self.dns == other.dns
    }
}

#[derive(Debug)]
pub(crate) struct PhysicalInterface {
    pub network: Network,
    binding: Arc<PhysicalBinding>,
}

/// Socket binding and DNS stay valid when only a network's default role or label changes.
#[derive(Debug)]
struct PhysicalBinding {
    id: u64,
    resolver: DnsResolver,
    nodes: Mutex<Observations<Url>>,
    direct: Mutex<Observations<(EndpointId, TransportAddr)>>,
}

impl PhysicalInterface {
    fn new(network: Network, previous: Option<&Self>) -> Self {
        let binding = previous
            .filter(|previous| previous.network.same_binding(&network))
            .map(|previous| previous.binding.clone())
            .unwrap_or_else(|| Arc::new(PhysicalBinding::new(&network)));
        Self { network, binding }
    }

    pub(super) fn shares_binding(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.binding, &other.binding)
    }

    fn dial_interface(&self) -> Arc<dyn DialInterface> {
        self.binding.clone()
    }

    pub(crate) fn node_reachability(&self, url: &Url) -> Reachability {
        self.binding.nodes.lock().expect("interface node observations").get(&node_key(url))
    }

    pub(crate) fn record_node(&self, url: Url, result: Reachability) {
        self.binding.nodes.lock().expect("interface node observations").record(node_key(&url), result);
    }

    pub(super) fn direct_reachability(&self, peer: EndpointId, addr: &TransportAddr) -> Reachability {
        self.binding.direct.lock().expect("interface direct observations").get(&(peer, addr.clone()))
    }

    pub(super) fn record_direct(&self, peer: EndpointId, addr: TransportAddr, result: Reachability) {
        self.binding.direct.lock().expect("interface direct observations").record((peer, addr), result);
    }
}

fn node_key(url: &Url) -> Url {
    match url.scheme() {
        "http" | "https" => paxri_config::relay_url_key(url),
        _ => url.clone(),
    }
}

impl DialInterface for PhysicalInterface {
    fn resolver(&self) -> &DnsResolver {
        self.binding.resolver()
    }

    fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()> {
        self.binding.bind(socket, destination)
    }
}

impl PhysicalBinding {
    fn new(network: &Network) -> Self {
        #[cfg(target_os = "android")]
        let resolver = android::resolver(network.id);
        #[cfg(not(target_os = "android"))]
        let resolver = {
            // The nameservers and the sockets used to reach them must belong to
            // the same interface as the carrier. A private DNS server on a
            // secondary NIC is often unreachable through the default route.
            let builder = DnsResolver::builder()
                .with_fallback_mode(FallbackMode::Never)
                .with_socket_binder(Arc::new(PhysicalDnsBinding(network.id)));
            if network.dns.is_empty() {
                builder.with_system_defaults().build()
            } else {
                builder
                    .add_nameserver_configs(network.dns.iter().copied().map(NameserverConfig::udp))
                    .build()
            }
        };
        Self { id: network.id, resolver, nodes: Default::default(), direct: Default::default() }
    }
}

impl DialInterface for PhysicalBinding {
    fn resolver(&self) -> &DnsResolver {
        &self.resolver
    }

    fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()> {
        #[cfg(target_os = "android")]
        {
            let _ = destination;
            android::bind(socket, self.id)
        }
        #[cfg(not(target_os = "android"))]
        {
            bind_network(socket, self.id, destination)
        }
    }
}

#[cfg(not(target_os = "android"))]
#[derive(Debug)]
struct PhysicalDnsBinding(u64);

#[cfg(not(target_os = "android"))]
impl SocketBinder for PhysicalDnsBinding {
    fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()> {
        bind_network(socket, self.0, destination)
    }
}

#[cfg(not(target_os = "android"))]
fn bind_network(socket: &socket2::Socket, id: u64, destination: SocketAddr) -> io::Result<()> {
    let index = u32::try_from(id)
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or(io::ErrorKind::InvalidInput)?;
    bind_interface(socket, index, destination)
}

#[cfg(not(target_os = "android"))]
pub(super) fn physical_networks(interfaces: &[OsInterface]) -> Vec<Network> {
    use netdev::interface::types::InterfaceType;
    interfaces.iter().cloned()
        .filter(|i| {
            if i.index == 0 || !i.is_up() || i.is_loopback() {
                return false;
            }
            // Radio modems can legitimately have point-to-point flags.
            if matches!(
                i.if_type,
                InterfaceType::Wwan
                    | InterfaceType::Wwanpp
                    | InterfaceType::Wwanpp2
                    | InterfaceType::Wireless80211
                    | InterfaceType::GenericModem
            ) {
                return true;
            }
            if i.is_tun() || matches!(i.if_type, InterfaceType::Tunnel | InterfaceType::Ppp) {
                return false;
            }
            #[cfg(windows)]
            {
                use windows_sys::Win32::NetworkManagement::IpHelper::{GetIfEntry2, MIB_IF_ROW2};
                let mut row = MIB_IF_ROW2 {
                    InterfaceIndex: i.index,
                    ..Default::default()
                };
                // HardwareInterface is the low bit. TAP and filter adapters may also report Ethernet.
                unsafe {
                    GetIfEntry2(&mut row) == 0 && row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
                }
            }
            #[cfg(target_os = "linux")]
            {
                let tap = std::path::Path::new("/sys/class/net")
                    .join(&i.name)
                    .join("tun_flags")
                    .exists();
                !tap && (i.is_physical()
                    || i.if_type == InterfaceType::Ethernet && i.gateway.is_some())
            }
            #[cfg(not(any(windows, target_os = "linux")))]
            {
                i.is_physical()
            }
        })
        .map(|i| {
            let mut addresses = i
                .ipv4
                .iter()
                .map(|a| IpAddr::V4(a.addr()))
                .chain(i.ipv6.iter().map(|a| IpAddr::V6(a.addr())))
                .filter(|a| {
                    !a.is_loopback()
                        && !a.is_unspecified()
                        && !a.is_multicast()
                        && !matches!(a, IpAddr::V6(v6) if v6.is_unicast_link_local())
                })
                .collect::<Vec<_>>();
            addresses.sort_unstable();
            let mut dns: Vec<_> = i
                .dns_servers
                .iter()
                .copied()
                .filter(|s| !s.is_loopback() && !s.is_unspecified())
                .collect();
            if let Some(router) = i.gateway
                && dns.is_empty()
            {
                dns.extend(router.ipv4.into_iter().map(IpAddr::V4));
            }
            let transport = match i.if_type {
                InterfaceType::Wireless80211 => NetworkTransport::Wifi,
                InterfaceType::Wwan
                | InterfaceType::Wwanpp
                | InterfaceType::Wwanpp2
                | InterfaceType::GenericModem => NetworkTransport::Cellular,
                InterfaceType::Ethernet => NetworkTransport::Ethernet,
                _ => NetworkTransport::Other,
            };
            Network {
                id: u64::from(i.index),
                addresses,
                dns,
                transport,
                default: i.default,
            }
        })
        .filter(|n| !n.addresses.is_empty())
        .collect()
}

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
pub(super) fn physical_networks(_: &[OsInterface]) -> Vec<Network> { android::networks() }

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn bind_interface(
    socket: &socket2::Socket,
    index: NonZeroU32,
    destination: SocketAddr,
) -> io::Result<()> {
    if destination.is_ipv4() {
        socket.bind_device_by_index_v4(Some(index))
    } else {
        socket.bind_device_by_index_v6(Some(index))
    }
}

#[cfg(windows)]
fn bind_interface(
    socket: &socket2::Socket,
    index: NonZeroU32,
    destination: SocketAddr,
) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        IP_UNICAST_IF, IPPROTO_IP, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET, SOCKET_ERROR,
        WSAGetLastError, setsockopt,
    };
    let (level, option, value) = if destination.is_ipv4() {
        (IPPROTO_IP, IP_UNICAST_IF, index.get().to_be())
    } else {
        (IPPROTO_IPV6, IPV6_UNICAST_IF, index.get())
    };
    // Winsock takes the IPv4 interface index in network byte order and IPv6 in host order.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as SOCKET,
            level,
            option,
            (&value as *const u32).cast(),
            size_of::<u32>() as i32,
        )
    };
    if result == SOCKET_ERROR {
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    } else {
        Ok(())
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn bind_interface(_: &socket2::Socket, _: NonZeroU32, _: SocketAddr) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

type Binding = Option<Arc<dyn DialInterface>>;
type Physical = Arc<PhysicalInterface>;

#[derive(Debug)]
struct Node {
    binding: watch::Sender<Binding>,
    rtts: Option<EgressRtts>,
    measured: std::time::Instant,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            binding: Default::default(),
            rtts: None,
            measured: std::time::Instant::now(),
        }
    }
}

/// Skips an application proxy while retaining OS routing, including a permitted VPN.
#[derive(Debug)]
struct WithoutHttpProxy(DnsResolver);
impl DialInterface for WithoutHttpProxy {
    fn resolver(&self) -> &DnsResolver {
        &self.0
    }
    fn bind(&self, _: &socket2::Socket, _: SocketAddr) -> io::Result<()> {
        Ok(())
    }
}

fn uses_http_proxy(url: &Url) -> bool {
    use iroh_relay::client::has_system_proxy;
    match url.scheme() {
        "http" | "https" => has_system_proxy(url),
        _ => paxri_config::nodes::TurnEndpoint::parse(url)
            .ok()
            .and_then(|e| e.stream_url())
            .is_some_and(|u| has_system_proxy(&u)),
    }
}

#[derive(Debug, Default)]
struct State {
    // Observe physical interfaces without selecting them for ordinary primary dials.
    probe_only: bool,
    candidates: Vec<Physical>,
    without_http_proxy: Binding,
    nodes: BTreeMap<Url, Node>,
    interface_watches: BTreeMap<u64, watch::Sender<Binding>>,
    generation: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Routes {
    state: Option<Arc<Mutex<State>>>,
    topology: NetworkTelemetry,
}

impl Routes {
    #[cfg(test)]
    pub(super) fn with_networks(networks: Vec<Network>) -> Self {
        let routes = Self { state: Some(Default::default()), ..Default::default() };
        routes.replace(networks);
        routes
    }

    pub(crate) async fn configured(enabled: bool) -> Self {
        Self::configured_for_network(enabled, false).await
    }

    pub(crate) async fn configured_for_network(allow_bypass: bool, allow_multi: bool) -> Self {
        let routes = Self {
            state: (allow_bypass || allow_multi).then(|| Arc::new(Mutex::new(State {
                probe_only: !allow_bypass,
                ..Default::default()
            }))),
            ..Default::default()
        };
        routes.topology.initialize(&routes).await;
        routes
    }

    pub(crate) fn enabled(&self) -> bool {
        self.state.is_some()
    }

    pub(crate) fn topology(&self) -> &NetworkTelemetry { &self.topology }

    #[cfg(test)]
    pub(super) fn replace(&self, networks: Vec<Network>) -> bool {
        let changed = self.replace_bindings(networks);
        if changed { self.topology.publish_test(self.candidates()); }
        changed
    }

    pub(super) fn replace_bindings(&self, mut networks: Vec<Network>) -> bool {
        let Some(state) = &self.state else { return false };
        networks.sort_unstable();
        networks.dedup_by_key(|n| n.id);
        let mut state = state.lock().expect("egress routes");
        // Retain active actors and recent samples between the five-minute probe rounds.
        state.nodes.retain(|_, n| {
            n.binding.receiver_count() > 0 || n.measured.elapsed() < Duration::from_secs(900)
        });
        if networks
            .iter()
            .eq(state.candidates.iter().map(|r| &r.network))
        {
            return false;
        }
        let candidates = networks
            .into_iter()
            .map(|network| {
                let previous = state.candidates.iter().find(|r| r.network.id == network.id);
                if let Some(previous) = previous
                    && previous.network == network
                {
                    return previous.clone();
                }
                Arc::new(PhysicalInterface::new(network, previous.map(AsRef::as_ref)))
            })
            .collect::<Vec<_>>();
        let unbound = state.without_http_proxy.clone();
        for node in state.nodes.values_mut() {
            let invalidated = node.binding.send_if_modified(|selected| {
                if !route_matches(selected, &unbound)
                    && selected.as_ref().is_some_and(|r| {
                        !candidates
                            .iter()
                            .any(|c| Arc::ptr_eq(&c.dial_interface(), r))
                    })
                {
                    *selected = None;
                    true
                } else {
                    false
                }
            });
            // An unrelated interface change must not reset a live route's switch margin.
            if invalidated {
                node.rtts = None;
            }
        }
        state.interface_watches.retain(|id, tx| {
            if tx.receiver_count() == 0 {
                return false;
            }
            let next = candidates
                .iter()
                .find(|c| c.network.id == *id)
                .map(|c| c.dial_interface());
            tx.send_if_modified(|current| {
                if route_matches(current, &next) {
                    false
                } else {
                    *current = next;
                    true
                }
            });
            true
        });
        state.candidates = candidates;
        state.generation = state.generation.wrapping_add(1);
        true
    }

    pub(super) fn invalidate_system_route(&self) {
        if let Some(state) = &self.state {
            let mut state = state.lock().expect("egress routes");
            let unbound = state.without_http_proxy.clone();
            for node in state.nodes.values_mut() {
                if node.binding.borrow().is_none()
                    || route_matches(&node.binding.borrow(), &unbound)
                {
                    node.rtts = None;
                    node.binding.send_modify(|_| {});
                }
            }
            state.generation = state.generation.wrapping_add(1);
        }
    }

    pub(crate) fn candidates(&self) -> Vec<Physical> {
        self.state
            .as_ref()
            .map(|s| s.lock().expect("egress routes").candidates.clone())
            .unwrap_or_default()
    }

    #[cfg(target_os = "android")]
    pub(crate) fn interface_count(&self) -> usize {
        self.state
            .as_ref()
            .map(|s| s.lock().expect("egress routes").candidates.len())
            .unwrap_or(0)
    }

    /// Resolve an actual pinned binding, not merely a reusable numeric interface ID.
    pub(crate) fn physical_for_watch(&self, mut watch: InterfaceWatch) -> Option<Physical> {
        let binding = watch.current()?;
        self.candidates().into_iter().find(|c| Arc::ptr_eq(&c.dial_interface(), &binding))
    }

    pub(crate) fn default_interface_id(&self) -> Option<u64> {
        self.state.as_ref().and_then(|s| {
            s.lock()
                .expect("egress routes")
                .candidates
                .iter()
                .find(|c| c.network.default)
                .map(|c| c.network.id)
        })
    }

    pub(crate) fn selected_interface_id(&self, url: &Url) -> Option<u64> {
        let state = self.state.as_ref()?.lock().expect("egress routes");
        let selected = state.nodes.get(url)?.binding.borrow().clone()?;
        state
            .candidates
            .iter()
            .find(|c| Arc::ptr_eq(&c.dial_interface(), &selected))
            .map(|c| c.network.id)
    }

    pub(crate) fn interface_for_ip(&self, ip: IpAddr) -> Option<u64> {
        let ip = ip.to_canonical();
        self.state.as_ref().and_then(|s| {
            s.lock()
                .expect("egress routes")
                .candidates
                .iter()
                .find(|c| c.network.addresses.iter().any(|a| a.to_canonical() == ip))
                .map(|c| c.network.id)
        })
    }

    /// Physical interfaces eligible for auxiliary paths without bypassing VPN/proxy on a single NIC.
    ///
    /// When `allow_primary_bypass` is false, requires at least two physical interfaces and never
    /// selects the primary/default physical interface on its own.
    pub(crate) fn secondary_candidates(
        &self,
        primary_if: Option<u64>,
        allow_primary_bypass: bool,
    ) -> Vec<Physical> {
        let candidates = self.candidates();
        if !allow_primary_bypass && candidates.len() < 2 {
            return Vec::new();
        }
        let default_if = candidates
            .iter()
            .find(|c| c.network.default)
            .map(|c| c.network.id);
        // A VPN may hide the default physical interface. Unknown does not make every
        // physical network a secondary route that is allowed to bypass that VPN.
        if !allow_primary_bypass && primary_if.is_none() && default_if.is_none() {
            return Vec::new();
        }
        candidates
            .into_iter()
            .filter(|c| {
                if let Some(pid) = primary_if
                    && c.network.id == pid
                {
                    return false;
                }
                if !allow_primary_bypass && primary_if.is_none() && default_if == Some(c.network.id)
                {
                    return false;
                }
                true
            })
            .collect()
    }

    /// Return a live `InterfaceWatch` pinned to one physical interface. Address or DNS changes
    /// replace its binding; removal changes it to `None`. Default-role or label changes stay silent.
    pub(crate) fn watch_interface(&self, id: u64) -> Option<InterfaceWatch> {
        let state = self.state.as_ref()?;
        let mut state = state.lock().expect("egress routes");
        let iface = state
            .candidates
            .iter()
            .find(|c| c.network.id == id)
            .cloned()?;
        let binding: Binding = Some(iface.dial_interface());
        let rx = match state.interface_watches.entry(id) {
            std::collections::btree_map::Entry::Occupied(entry) => {
                let tx = entry.into_mut();
                tx.send_if_modified(|current| {
                    if route_matches(current, &binding) {
                        false
                    } else {
                        *current = binding;
                        true
                    }
                });
                tx.subscribe()
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(watch::channel(binding).0).subscribe()
            }
        };
        Some(InterfaceWatch::new(rx))
    }

    fn receiver(&self, url: &Url) -> InterfaceWatch {
        let Some(state) = &self.state else {
            return InterfaceWatch::default();
        };
        let mut state = state.lock().expect("egress routes");
        let tx = state.nodes.entry(url.clone()).or_default();
        InterfaceWatch::new(tx.binding.subscribe())
    }

    pub(crate) fn selected(&self, url: &Url) -> InterfaceWatch {
        self.receiver(url).with_system_proxy()
    }

    pub(crate) fn rtts(&self, url: &Url) -> Option<EgressRtts> {
        self.state
            .as_ref()?
            .lock()
            .expect("egress routes")
            .nodes
            .get(url)?
            .rtts
    }

    pub(crate) fn relay_watch(&self) -> InterfaceWatch {
        InterfaceWatch::per_relay(Arc::new(self.clone())).with_system_proxy()
    }

    /// Probe all routes to the same node. Publish only a current, completed round.
    pub(crate) async fn measure<F, Fut>(&self, url: &Url, mut probe: F) -> Option<Duration>
    where
        F: FnMut(InterfaceWatch) -> Fut,
        Fut: Future<Output = Option<Duration>>,
    {
        let Some(state) = &self.state else {
            return probe(InterfaceWatch::default().with_system_proxy()).await;
        };
        let explicit_proxy = uses_http_proxy(url);
        let (generation, candidates) = {
            let mut s = state.lock().expect("egress routes");
            let mut routes: Vec<Binding> = vec![None];
            // Reuse the existing bounded node probe round. Multi-only Android
            // still learns from on-demand carrier setup; never wake cellular
            // just to collect auxiliary observations.
            if !s.probe_only {
                routes.extend(s.candidates.iter().map(|r| Some(r.dial_interface())));
            } else if !cfg!(target_os = "android")
                && s.candidates.len() >= 2
                && s.candidates.iter().any(|r| r.network.default)
            {
                // Multi-only does not authorize bypassing the default NIC's
                // proxy/VPN. Probe only independently identified secondaries.
                routes.extend(s.candidates.iter().filter(|r| !r.network.default).map(|r| Some(r.dial_interface())));
            }
            if explicit_proxy && !s.probe_only {
                let direct = s
                    .without_http_proxy
                    .get_or_insert_with(|| Arc::new(WithoutHttpProxy(DnsResolver::new())));
                routes.push(Some(direct.clone()));
            }
            (s.generation, routes)
        };
        let attempts = candidates
            .into_iter()
            .enumerate()
            .map(|(index, route)| {
                let watch = match &route {
                    None => InterfaceWatch::default().with_system_proxy(),
                    Some(route) => InterfaceWatch::new(watch::channel(Some(route.clone())).1),
                };
                let attempt = probe(watch);
                async move { (route, index, attempt.await) }
            })
            .collect::<Vec<_>>();
        let samples: Vec<_> = stream::iter(attempts).buffer_unordered(4).collect().await;
        let mut s = state.lock().expect("egress routes");
        if generation != s.generation {
            return None;
        }
        for (route, _, rtt) in &samples {
            if let Some(binding) = route
                && let Some(interface) = s.candidates.iter().find(|c| Arc::ptr_eq(&c.dial_interface(), binding))
            {
                let result = rtt.map_or(Reachability::Failed, |rtt| Reachability::Reachable(Some(rtt)));
                interface.record_node(url.clone(), result);
                log::debug!("Carrier probe if={} node={} result={result:?}", interface.network.id, url);
            }
        }
        let probe_only = s.probe_only;
        let tx = s.nodes.entry(url.clone()).or_default();
        let current = tx.binding.borrow().clone();
        let mut measured: Vec<_> = samples
            .into_iter()
            .filter(|(r, _, _)| !probe_only || r.is_none())
            .filter_map(|(r, i, t)| Some((r, i, t?)))
            .collect();
        measured.sort_by_key(|(_, i, t)| (*t, *i));
        // Require a clear latency advantage before replacing an already-measured route
        // so routine jitter or stress-test queueing does not tear down live TURN/relay carriers.
        let switch_margin = |fastest: Duration| {
            if tx.rtts.is_some() {
                (fastest / 4).max(Duration::from_millis(20))
            } else {
                Duration::from_millis(5)
            }
        };
        let winner = measured.first().and_then(|(_, _, fastest)| {
            let keep_limit = fastest.saturating_add(switch_margin(*fastest));
            measured
                .iter()
                .find(|(r, _, t)| route_matches(r, &current) && *t <= keep_limit)
                .or_else(|| measured.first())
        });
        let next = winner.and_then(|(r, _, _)| r.clone());
        if winner.is_some() && !route_matches(&next, &current) {
            tx.binding.send_replace(next);
        }
        tx.measured = std::time::Instant::now();
        tx.rtts = Some(EgressRtts {
            system_ms: measured
                .iter()
                .find(|(r, _, _)| r.is_none())
                .map(|(_, _, t)| t.as_millis() as u64),
            bypass_ms: winner
                .filter(|(r, _, _)| r.is_some())
                .or_else(|| measured.iter().find(|(r, _, _)| r.is_some()))
                .map(|(_, _, t)| t.as_millis() as u64),
            selected: winner.map(|(r, _, _)| {
                if r.is_some() {
                    EgressRoute::Bypass
                } else {
                    EgressRoute::System
                }
            }),
        });
        winner.map(|(_, _, t)| *t)
    }
}

fn route_matches(left: &Binding, right: &Binding) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl RelayInterfaces for Routes {
    fn for_relay(&self, url: &iroh::RelayUrl) -> InterfaceWatch {
        self.receiver(url).with_system_proxy()
    }
}

#[cfg(test)]
mod tests;
