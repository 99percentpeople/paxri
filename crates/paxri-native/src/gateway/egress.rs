//! One physical network selection for gateway data sockets and relay measurements.
use iroh::dns::{DnsResolver, FallbackMode, NameserverConfig};
use iroh_relay::client::{DialInterface, InterfaceWatch};
use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
};
use tokio::sync::watch;

use super::lan_mapping::{LanRouter, candidates};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Adapter {
    pub physical: bool,
    pub default: bool,
    pub dns: Vec<IpAddr>,
}

pub(super) type Routers = BTreeMap<LanRouter, Adapter>;

#[derive(Debug)]
struct PhysicalInterface {
    index: NonZeroU32,
    resolver: DnsResolver,
}

impl DialInterface for PhysicalInterface {
    fn resolver(&self) -> &DnsResolver {
        &self.resolver
    }

    fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()> {
        if destination.ip().is_loopback() {
            return Ok(());
        }
        bind_interface(socket, self.index, destination)
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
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

pub(crate) struct PhysicalNetwork {
    publish: watch::Sender<Option<Arc<dyn DialInterface>>>,
    selected: Option<(LanRouter, Vec<IpAddr>)>,
}

impl PhysicalNetwork {
    pub(crate) async fn configured(enabled: bool) -> Option<Self> {
        if !enabled {
            return None;
        }
        let mut network = Self {
            publish: watch::channel(None).0,
            selected: None,
        };
        let routers = tokio::task::spawn_blocking(candidates)
            .await
            .unwrap_or_default();
        network.update(&routers, None);
        Some(network)
    }

    pub(crate) fn subscribe(&self) -> InterfaceWatch {
        InterfaceWatch::new(self.publish.subscribe())
    }

    pub(super) fn update(
        &mut self,
        routers: &Routers,
        mapped: Option<LanRouter>,
    ) -> Option<Ipv4Addr> {
        let previous = self.selected.as_ref().map(|(r, _)| *r);
        let router = mapped.or_else(|| {
            routers
                .iter()
                .min_by_key(|(r, a)| (!a.physical, !a.default, Some(**r) != previous, **r))
                .map(|(r, _)| *r)
        });
        let selected = router.and_then(|r| Some((r, routers.get(&r)?.dns.clone())));
        if self.selected != selected {
            let binding = selected.as_ref().and_then(|(r, dns)| {
                let index = NonZeroU32::new(r.interface)?;
                // An on-link DNS server also works when a VPN supplies synthetic addresses.
                let router = IpAddr::V4(r.gateway);
                let servers = dns
                    .iter()
                    .copied()
                    .chain((!dns.contains(&router)).then_some(router));
                let resolver = DnsResolver::builder()
                    .with_fallback_mode(FallbackMode::Never)
                    .add_nameserver_configs(servers.map(NameserverConfig::udp))
                    .build();
                Some(Arc::new(PhysicalInterface { index, resolver }) as Arc<dyn DialInterface>)
            });
            self.publish.send_replace(binding);
            self.selected = selected;
        }
        router.map(|r| r.local)
    }
}
