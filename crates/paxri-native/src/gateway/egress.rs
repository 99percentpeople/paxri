//! Measure the system route and available non-VPN routes independently for each destination.
use futures_util::{StreamExt, stream};
use iroh::dns::DnsResolver;
#[cfg(not(target_os = "android"))]
use iroh::dns::{FallbackMode, NameserverConfig};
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

/// An OS network identity. A link or DNS change invalidates its previous measurements.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
pub(crate) struct Network {
    pub id: u64,
    pub addresses: Vec<IpAddr>,
    pub dns: Vec<IpAddr>,
}

#[derive(Debug)]
pub(crate) struct PhysicalInterface {
    pub network: Network,
    resolver: DnsResolver,
}

impl PhysicalInterface {
    fn new(network: Network) -> Self {
        #[cfg(target_os = "android")]
        let resolver = android::resolver(network.id);
        #[cfg(not(target_os = "android"))]
        let resolver = if network.dns.is_empty() {
            DnsResolver::new()
        } else {
            DnsResolver::builder()
                .with_fallback_mode(FallbackMode::Never)
                .add_nameserver_configs(network.dns.iter().copied().map(NameserverConfig::udp))
                .build()
        };
        Self { network, resolver }
    }
}

impl DialInterface for PhysicalInterface {
    fn resolver(&self) -> &DnsResolver {
        &self.resolver
    }

    fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()> {
        #[cfg(target_os = "android")]
        {
            let _ = destination;
            android::bind(socket, self.network.id)
        }
        #[cfg(not(target_os = "android"))]
        {
            let index = u32::try_from(self.network.id)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or(io::ErrorKind::InvalidInput)?;
            bind_interface(socket, index, destination)
        }
    }
}

#[cfg(not(target_os = "android"))]
fn networks() -> Vec<Network> {
    use netdev::interface::types::InterfaceType;
    netdev::get_interfaces()
        .into_iter()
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
            Network {
                id: u64::from(i.index),
                addresses,
                dns,
            }
        })
        .filter(|n| !n.addresses.is_empty())
        .collect()
}

#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(target_os = "android")]
use android::networks;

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
    candidates: Vec<Physical>,
    without_http_proxy: Binding,
    nodes: BTreeMap<Url, Node>,
    generation: watch::Sender<u64>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Routes(Option<Arc<Mutex<State>>>);

impl Routes {
    #[cfg(test)]
    pub(super) fn with_networks(networks: Vec<Network>) -> Self {
        let routes = Self(Some(Default::default()));
        routes.replace(networks);
        routes
    }

    pub(crate) async fn configured(enabled: bool) -> Self {
        let routes = Self(enabled.then(Default::default));
        routes.refresh().await;
        routes
    }

    pub(crate) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) async fn refresh(&self) -> bool {
        if !self.enabled() {
            return false;
        }
        let Ok(networks) = tokio::task::spawn_blocking(networks).await else {
            return false;
        };
        self.replace(networks)
    }

    fn replace(&self, mut networks: Vec<Network>) -> bool {
        let Some(state) = &self.0 else { return false };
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
            .map(|n| {
                state
                    .candidates
                    .iter()
                    .find(|r| r.network == n)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(PhysicalInterface::new(n)))
            })
            .collect::<Vec<_>>();
        let unbound = state.without_http_proxy.clone();
        for node in state.nodes.values_mut() {
            node.rtts = None;
            node.binding.send_if_modified(|selected| {
                if !route_matches(selected, &unbound)
                    && selected.as_ref().is_some_and(|r| {
                        !candidates
                            .iter()
                            .any(|c| Arc::ptr_eq(&(c.clone() as Arc<dyn DialInterface>), r))
                    })
                {
                    *selected = None;
                    true
                } else {
                    false
                }
            });
        }
        state.candidates = candidates;
        state.generation.send_modify(|n| *n = n.wrapping_add(1));
        true
    }

    pub(super) fn system_changed(&self) {
        if let Some(state) = &self.0 {
            let mut state = state.lock().expect("egress routes");
            let unbound = state.without_http_proxy.clone();
            for node in state.nodes.values_mut() {
                node.rtts = None;
                if node.binding.borrow().is_none()
                    || route_matches(&node.binding.borrow(), &unbound)
                {
                    node.binding.send_modify(|_| {});
                }
            }
            state.generation.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    pub(crate) fn changes(&self) -> Option<watch::Receiver<u64>> {
        self.0
            .as_ref()
            .map(|s| s.lock().expect("egress routes").generation.subscribe())
    }

    pub(crate) async fn changed(watch: &mut Option<watch::Receiver<u64>>) {
        if let Some(rx) = watch
            && rx.changed().await.is_ok()
        {
            return;
        }
        std::future::pending().await
    }

    pub(crate) fn candidates(&self) -> Vec<Physical> {
        self.0
            .as_ref()
            .map(|s| s.lock().expect("egress routes").candidates.clone())
            .unwrap_or_default()
    }

    fn receiver(&self, url: &Url) -> InterfaceWatch {
        let Some(state) = &self.0 else {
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
        self.0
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
        let Some(state) = &self.0 else {
            return probe(InterfaceWatch::default().with_system_proxy()).await;
        };
        let explicit_proxy = uses_http_proxy(url);
        let (generation, candidates) = {
            let mut s = state.lock().expect("egress routes");
            let mut routes: Vec<Binding> = vec![None];
            routes.extend(
                s.candidates
                    .iter()
                    .map(|r| Some(r.clone() as Arc<dyn DialInterface>)),
            );
            if explicit_proxy {
                let direct = s
                    .without_http_proxy
                    .get_or_insert_with(|| Arc::new(WithoutHttpProxy(DnsResolver::new())));
                routes.push(Some(direct.clone()));
            }
            (*s.generation.borrow(), routes)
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
        if generation != *s.generation.borrow() {
            return None;
        }
        let tx = s.nodes.entry(url.clone()).or_default();
        let current = tx.binding.borrow().clone();
        let mut measured: Vec<_> = samples
            .into_iter()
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
