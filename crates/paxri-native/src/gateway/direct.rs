//! Additional interface-bound UDP paths on the same authenticated QUIC connection.
//! Only ordinary IP:port candidates leave this endpoint. The custom address below
//! identifies an outbound socket locally so QUIC can measure it independently.
use super::egress::{PhysicalInterface, Routes};
use futures_util::task::AtomicWaker;
use iroh::{
    Endpoint,
    endpoint::{
        Connection,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::{CustomAddr, TransportAddr};
use iroh_relay::client::DialInterface;
use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{io::ReadBuf, net::UdpSocket};

pub(super) const ID: u64 = 0x7061_7872_6944;
type Token = [u8; 16];

#[derive(Debug)]
struct Socket {
    token: Token,
    interface: Arc<PhysicalInterface>,
    local: SocketAddr,
    udp: UdpSocket,
}

impl Socket {
    fn bind(interface: &Arc<PhysicalInterface>, ip: IpAddr) -> io::Result<Self> {
        let addr = SocketAddr::new(ip, 0);
        let socket = socket2::Socket::new(
            socket2::Domain::for_address(addr),
            socket2::Type::DGRAM,
            None,
        )?;
        interface.bind(&socket, addr)?;
        socket.set_nonblocking(true)?;
        if ip.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.bind(&addr.into())?;
        let udp = UdpSocket::from_std(socket.into())?;
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(io::Error::other)?;
        Ok(Self {
            token,
            interface: interface.clone(),
            local: udp.local_addr()?,
            udp,
        })
    }

    fn path(&self, peer: SocketAddr) -> CustomAddr {
        let mut data = Vec::with_capacity(34);
        data.extend(self.token);
        data.extend(peer.port().to_be_bytes());
        match peer.ip() {
            IpAddr::V4(ip) => data.extend(ip.octets()),
            IpAddr::V6(ip) => data.extend(ip.octets()),
        }
        CustomAddr::from_parts(ID, &data)
    }
}

fn decode(addr: &CustomAddr) -> Option<(Token, SocketAddr)> {
    if addr.id() != ID {
        return None;
    }
    let (token, rest) = addr.data().split_at_checked(16)?;
    let (port, ip) = rest.split_at_checked(2)?;
    let ip = match ip.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(ip).ok()?),
        16 => IpAddr::from(<[u8; 16]>::try_from(ip).ok()?),
        _ => return None,
    };
    Some((
        token.try_into().ok()?,
        SocketAddr::new(ip, u16::from_be_bytes(port.try_into().ok()?)),
    ))
}

pub(super) fn address(addr: &CustomAddr) -> Option<SocketAddr> {
    decode(addr).map(|(_, a)| a)
}

#[derive(Debug, Default)]
struct Sockets {
    sockets: Vec<Arc<Socket>>,
    next: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct DirectUdp {
    sockets: Arc<Mutex<Sockets>>,
    ready: Arc<AtomicWaker>,
    routes: Routes,
    published: n0_watcher::Watchable<Vec<CustomAddr>>,
    changed: tokio::sync::watch::Sender<u64>,
}

impl DirectUdp {
    pub(crate) fn new(routes: Routes) -> Self {
        let network = Self {
            routes,
            sockets: Default::default(),
            ready: Default::default(),
            changed: Default::default(),
            published: n0_watcher::Watchable::new(Vec::new()),
        };
        network.refresh();
        network
    }

    pub(super) fn refresh(&self) {
        let mut state = self.sockets.lock().expect("direct UDP sockets");
        let mut next = Vec::new();
        for interface in self.routes.candidates() {
            for ip in &interface.network.addresses {
                if let Some(socket) = state
                    .sockets
                    .iter()
                    .find(|s| s.local.ip() == *ip && Arc::ptr_eq(&s.interface, &interface))
                {
                    next.push(socket.clone());
                } else {
                    match Socket::bind(&interface, *ip) {
                        Ok(socket) => next.push(Arc::new(socket)),
                        Err(err) => log::debug!("Additional UDP path on {ip} unavailable: {err}"),
                    }
                }
            }
        }
        if state
            .sockets
            .iter()
            .map(|s| s.token)
            .eq(next.iter().map(|s| s.token))
        {
            return;
        }
        state.sockets = next;
        drop(state);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        self.ready.wake();
    }

    pub(super) fn addresses(&self) -> BTreeSet<SocketAddr> {
        self.sockets
            .lock()
            .expect("direct UDP sockets")
            .sockets
            .iter()
            .map(|s| s.local)
            .collect()
    }

    pub(super) fn local_ip(&self, addr: &CustomAddr) -> Option<IpAddr> {
        let (token, _) = decode(addr)?;
        self.sockets
            .lock()
            .expect("direct UDP sockets")
            .sockets
            .iter()
            .find(|socket| socket.token == token)
            .map(|socket| socket.local.ip())
    }

    #[cfg(target_os = "android")]
    pub(super) fn interface_count(&self) -> usize {
        self.sockets
            .lock()
            .expect("direct UDP sockets")
            .sockets
            .iter()
            .map(|s| s.interface.network.id)
            .collect::<BTreeSet<_>>()
            .len()
    }

    pub(super) async fn refresh_routes(&self) {
        self.routes.refresh().await;
        self.refresh();
    }

    /// Build per-interface outbound custom addresses for every locally bound socket
    /// matching `peer`'s address family.
    pub(super) fn candidate_paths(&self, peer: SocketAddr) -> Vec<(IpAddr, TransportAddr)> {
        if !valid_peer(peer) {
            return Vec::new();
        }
        let state = self.sockets.lock().expect("direct UDP sockets");
        state
            .sockets
            .iter()
            .filter(|s| s.local.is_ipv4() == peer.is_ipv4())
            .map(|s| (s.local.ip(), TransportAddr::Custom(s.path(peer))))
            .collect()
    }

    /// Keep interface-bound sockets updated when `allow_multi_interface` runs without
    /// `LanMapping` (i.e. when `allow_proxy_bypass` is disabled).
    pub(super) fn watch_interfaces(&self, endpoint: Endpoint) {
        let network = self.clone();
        tokio::spawn(async move {
            use iroh::Watcher;
            let mut os_changes = endpoint.watch_network_interfaces();
            #[cfg(target_os = "android")]
            let mut android_changes = super::egress::android::changes();
            loop {
                #[cfg(target_os = "android")]
                tokio::select! {
                    _ = endpoint.closed() => return,
                    event = os_changes.updated() => if event.is_err() { return; },
                    res = android_changes.changed() => if res.is_err() { return; },
                }
                #[cfg(not(target_os = "android"))]
                tokio::select! {
                    _ = endpoint.closed() => return,
                    event = os_changes.updated() => if event.is_err() { return; },
                }
                network.refresh_routes().await;
            }
        });
    }

    pub(super) fn monitor_peer(&self, endpoint: Endpoint, conn: Connection) {
        const MAX_OPEN_PATHS: usize = 6;
        const MAX_BYPASS_PATHS: usize = 2;
        let mut changes = self.changed.subscribe();
        let network = self.clone();
        tokio::spawn(async move {
            let mut previous = BTreeSet::new();
            let mut tried = BTreeSet::new();
            let probe = async {
                let mut tick = tokio::time::interval(Duration::from_secs(20));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tokio::select! { _ = tick.tick() => {}, res = changes.changed() => { if res.is_err() { return; } } }
                    let Some(info) = endpoint.remote_info(conn.remote_id()).await else {
                        continue;
                    };
                    let peers = info
                        .addrs()
                        .filter_map(|a| match a.addr() {
                            TransportAddr::Ip(addr) if valid_peer(*addr) => Some(*addr),
                            _ => None,
                        })
                        .collect::<BTreeSet<_>>();
                    let mut next = BTreeSet::new();
                    {
                        let state = network.sockets.lock().expect("direct UDP sockets");
                        for s in &state.sockets {
                            for addr in peers.iter().filter(|a| a.is_ipv4() == s.local.is_ipv4()) {
                                next.insert(TransportAddr::Custom(s.path(*addr)));
                            }
                        }
                    }
                    for path in previous.difference(&next) {
                        endpoint
                            .withdraw_remote_path(conn.remote_id(), path.clone())
                            .await;
                    }
                    tried.retain(|path| next.contains(path));
                    previous = next.clone();

                    // Only the QUIC client can open new paths; Policy::recheck already
                    // refreshes RTTs on open paths with paired PINGs and manages relays.
                    if !conn.side().is_client() {
                        continue;
                    }
                    let open: BTreeSet<_> = conn
                        .paths()
                        .iter()
                        .map(|p| p.remote_addr().clone())
                        .collect();
                    let has_direct = open.iter().any(|addr| {
                        super::paths::kind(addr) == paxri_core::connection::PathKind::Direct
                    });
                    let open_bypass = open
                        .iter()
                        .filter(|addr| matches!(addr, TransportAddr::Custom(a) if a.id() == ID))
                        .count();

                    let mut budget = MAX_OPEN_PATHS.saturating_sub(open.len());
                    if !has_direct {
                        for addr in peers {
                            if budget == 0 {
                                break;
                            }
                            let path = TransportAddr::Ip(addr);
                            if !open.contains(&path) {
                                endpoint.probe_connection_path(&conn, path).await;
                                budget -= 1;
                            }
                        }
                        if next.is_subset(&tried) {
                            tried.clear();
                        }
                    }

                    let mut bypass_budget =
                        MAX_BYPASS_PATHS.saturating_sub(open_bypass).min(budget);
                    for path in &next {
                        if bypass_budget == 0 {
                            break;
                        }
                        if open.contains(path) || tried.contains(path) {
                            continue;
                        }
                        tried.insert(path.clone());
                        endpoint.probe_connection_path(&conn, path.clone()).await;
                        bypass_budget -= 1;
                    }
                }
            };
            tokio::select! { _ = conn.closed() => {}, _ = probe => {} }
        });
    }
}

fn valid_peer(addr: SocketAddr) -> bool {
    let ip = addr.ip();
    addr.port() != 0
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v4) if v4.is_broadcast())
        && !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local())
}

impl CustomTransport for DirectUdp {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}

impl CustomSender for DirectUdp {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        addr.id() == ID
    }

    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        tx: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let Some((token, remote)) = decode(dst) else {
            return Poll::Ready(Ok(()));
        };
        let state = self.sockets.lock().expect("direct UDP sockets");
        let Some(socket) = state.sockets.iter().find(|s| s.token == token) else {
            return Poll::Ready(Ok(()));
        };
        if socket.udp.poll_send_ready(cx).is_pending() {
            return Poll::Pending;
        }
        for packet in tx
            .contents
            .chunks(tx.segment_size.unwrap_or(tx.contents.len()).max(1))
        {
            if socket.udp.try_send_to(packet, remote).is_err() {
                break;
            }
        }
        Poll::Ready(Ok(()))
    }

    fn is_path_recoverable(&self, addr: &CustomAddr, local_addrs: &[IpAddr]) -> bool {
        self.local_ip(addr)
            .is_some_and(|local_ip| super::turn::local_ip_recoverable(Some(local_ip), local_addrs))
    }
}

impl CustomEndpoint for DirectUdp {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        // Socket tokens are process-local. The gateway advertises ordinary IP endpoints.
        self.published.watch()
    }
    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(self.clone())
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        self.ready.register(cx.waker());
        let mut state = self.sockets.lock().expect("direct UDP sockets");
        let count = state.sockets.len();
        for offset in 0..count {
            let index = (state.next + offset) % count;
            let socket = &state.sockets[index];
            let mut read = ReadBuf::new(&mut bufs[0]);
            if let Poll::Ready(Ok(remote)) = socket.udp.poll_recv_from(cx, &mut read) {
                let len = read.filled().len();
                if len == 0 {
                    cx.waker().wake_by_ref();
                    continue;
                }
                infos[0] = RecvInfo::new(socket.path(remote), None);
                metas[0] = Default::default();
                metas[0].len = len;
                metas[0].stride = len;
                state.next = (index + 1) % count;
                return Poll::Ready(Ok(1));
            }
        }
        Poll::Pending
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result};
    use iroh::{EndpointAddr, RelayMode, endpoint::presets};
    use tokio::time::{sleep, timeout};

    #[tokio::test]
    async fn interface_udp_and_system_udp_carry_one_authenticated_stream() -> Result<()> {
        let local: SocketAddr = "127.0.0.1:0".parse()?;
        let routes = Routes::with_networks(vec![super::super::egress::Network {
            id: std::fs::read_to_string("/sys/class/net/lo/ifindex")?
                .trim()
                .parse()?,
            addresses: vec![local.ip()],
            dns: vec![],
        }]);
        let direct = DirectUdp::new(routes);
        let builder = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr(local)
        };
        let a = builder()?
            .add_custom_transport(Arc::new(direct.clone()))
            .path_selector(Arc::new(crate::gateway::paths::Policy::default()))
            .bind()
            .await?;
        let b = builder()?
            .alpns(vec![b"udp-routes".to_vec()])
            .bind()
            .await?;
        let peer = b.bound_sockets()[0];
        let bypass = direct
            .sockets
            .lock()
            .unwrap()
            .sockets
            .first()
            .context("loopback binding")?
            .path(peer);
        let remote = EndpointAddr::new(b.id()).with_ip_addr(peer);
        let (client, server) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(a.connect(remote, b"udp-routes").await?) },
            async { Ok::<_, anyhow::Error>(b.accept().await.context("server closed")?.await?) },
        )?;
        let (mut tx, mut rx) = client.open_bi().await?;
        let echo = tokio::spawn(async move {
            let (mut tx, mut rx) = server.accept_bi().await?;
            let mut byte = [0];
            for _ in 0..3 {
                rx.read_exact(&mut byte).await?;
                tx.write_all(&byte).await?;
            }
            tx.finish()?;
            let _ = tx.stopped().await;
            Ok::<_, anyhow::Error>(())
        });
        let system = TransportAddr::Ip(peer);
        for (i, path) in [system.clone(), TransportAddr::Custom(bypass), system]
            .into_iter()
            .enumerate()
        {
            assert!(a.prefer_connection_path(&client, path.clone()).await);
            timeout(Duration::from_secs(6), async {
                while !client
                    .paths()
                    .iter()
                    .any(|p| p.is_selected() && p.remote_addr() == &path)
                {
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .with_context(|| format!("selecting {path}"))?;
            tx.write_all(&[i as u8]).await?;
            let mut reply = [255];
            timeout(Duration::from_secs(2), rx.read_exact(&mut reply)).await??;
            assert_eq!(reply, [i as u8]);
        }
        tx.finish()?;
        echo.await??;
        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn closing_replaced_connection_reselects_surviving_connection_path() -> Result<()> {
        let local: SocketAddr = "127.0.0.1:0".parse()?;
        let routes = Routes::with_networks(vec![super::super::egress::Network {
            id: std::fs::read_to_string("/sys/class/net/lo/ifindex")?
                .trim()
                .parse()?,
            addresses: vec![local.ip()],
            dns: vec![],
        }]);
        let direct = DirectUdp::new(routes);
        let builder = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr(local)
        };
        let a = builder()?
            .add_custom_transport(Arc::new(direct.clone()))
            .path_selector(Arc::new(crate::gateway::paths::Policy::default()))
            .bind()
            .await?;
        let b = builder()?
            .alpns(vec![b"reselect".to_vec()])
            .path_selector(Arc::new(crate::gateway::paths::Policy::default()))
            .bind()
            .await?;
        let peer = b.bound_sockets()[0];
        let bypass_addr = direct
            .sockets
            .lock()
            .unwrap()
            .sockets
            .first()
            .context("loopback binding")?
            .path(peer);
        let bypass_local = direct
            .sockets
            .lock()
            .unwrap()
            .sockets
            .first()
            .context("loopback binding")?
            .local;
        let remote = EndpointAddr::new(b.id()).with_ip_addr(peer);

        // First connection moves exclusively onto the bypass UDP socket so server `b`'s
        // peer-wide `selected_path` points to `bypass_local`.
        let (c1, s1) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(a.connect(remote.clone(), b"reselect").await?) },
            async { Ok::<_, anyhow::Error>(b.accept().await.context("server closed")?.await?) },
        )?;
        assert!(
            a.probe_connection_path(&c1, TransportAddr::Custom(bypass_addr))
                .await
        );
        timeout(Duration::from_secs(6), async {
            while !s1
                .paths()
                .iter()
                .any(|p| p.remote_addr() == &TransportAddr::Ip(bypass_local))
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("server sees bypass path on first connection")?;
        // Withdraw the original system path on c1 so `s1` only keeps `bypass_local` selected.
        a.withdraw_remote_path(b.id(), TransportAddr::Ip(peer))
            .await;
        timeout(Duration::from_secs(6), async {
            while !s1
                .paths()
                .iter()
                .any(|p| p.is_selected() && p.remote_addr() == &TransportAddr::Ip(bypass_local))
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("server selects bypass_local on first connection")?;

        // Open a replacement connection while `c1` is still open; `s2` uses `a`'s system
        // socket, which differs from `b`'s current `selected_path` (`bypass_local`).
        let (c2, s2) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(a.connect(remote, b"reselect").await?) },
            async { Ok::<_, anyhow::Error>(b.accept().await.context("server closed")?.await?) },
        )?;

        // Closing the old connection must immediately re-run path selection on `b` so
        // `s2` does not stay stranded at `selected = None` ("Selecting path").
        c1.close(0u32.into(), b"replaced");
        timeout(Duration::from_secs(4), async {
            while !s2.paths().iter().any(|p| p.is_selected()) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("surviving connection must select a path after old connection closes")?;

        c2.close(0u32.into(), b"done");
        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn direct_udp_recoverability_tracks_socket_presence() -> Result<()> {
        let local: SocketAddr = "127.0.0.1:0".parse()?;
        let routes = Routes::with_networks(vec![super::super::egress::Network {
            id: std::fs::read_to_string("/sys/class/net/lo/ifindex")?
                .trim()
                .parse()?,
            addresses: vec![local.ip()],
            dns: vec![],
        }]);
        let direct = DirectUdp::new(routes);
        let peer: SocketAddr = "127.0.0.1:54321".parse()?;
        let active = direct
            .sockets
            .lock()
            .unwrap()
            .sockets
            .first()
            .context("loopback binding")?
            .path(peer);
        let unknown = CustomAddr::from_parts(ID, &[0u8; 22]);
        assert!(direct.is_path_recoverable(&active, &[local.ip()]));
        assert!(!direct.is_path_recoverable(&unknown, &[local.ip()]));
        Ok(())
    }
}
