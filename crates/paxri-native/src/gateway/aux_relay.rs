//! Interface-bound private iroh Relay carriers for auxiliary data connections.
//!
//! Each auxiliary link generates an ephemeral `SecretKey` and dials a relay URL bound to a
//! specific physical interface via `ClientBuilder::dial_interface`. Ephemeral identities never
//! displace the gateway's primary `EndpointId` registration on the relay server.
use anyhow::{Context as _, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use iroh::{
    Endpoint, EndpointId, RelayUrl, SecretKey, TransportAddr,
    dns::DnsResolver,
    endpoint::{
        Connection,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
    },
};
use iroh_base::CustomAddr;
use iroh_relay::{
    client::{ClientBuilder, ClientSink, ClientStream, InterfaceWatch},
    protos::relay::{ClientToRelayMsg, Datagrams, RelayToClientMsg},
    tls::{CaTlsConfig, default_provider},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    io,
    net::IpAddr,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    time::{interval, timeout},
};

pub(in crate::gateway) const ID: u64 = 0x7061_7872_6952;
const OUTBOUND_QUEUE: usize = 128;
const INBOUND_QUEUE: usize = 128;
const MAX_OUTBOUND_SOJOURN: Duration = Duration::from_millis(100);
const VALIDATE_TIMEOUT: Duration = Duration::from_secs(4);
const PROBE: &[u8; 6] = b"PRLY1\0";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::gateway) struct RelayCandidate {
    pub(in crate::gateway) url: paxri_config::Url,
    nonce: [u8; 16],
    pub(in crate::gateway) ephemeral_id: EndpointId,
}

impl RelayCandidate {
    fn new(url: paxri_config::Url, ephemeral_id: EndpointId) -> Result<Self> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        Ok(Self {
            url,
            nonce,
            ephemeral_id,
        })
    }

    pub(in crate::gateway) fn custom(&self) -> CustomAddr {
        let mut data = [0u8; 48];
        data[..16].copy_from_slice(&self.nonce);
        data[16..].copy_from_slice(self.ephemeral_id.as_bytes());
        CustomAddr::from_parts(ID, &data)
    }

    pub(in crate::gateway) fn valid(&self) -> bool {
        valid_url(&self.url)
    }
}

fn valid_url(url: &paxri_config::Url) -> bool {
    paxri_config::nodes::NodeList::Relays
        .parse(url.as_str())
        .is_ok()
}

/// Use the same sources as native relay routing: local configured/directory nodes and the
/// authenticated peer's known home relays. A control-frame URL alone is not a routing hint.
pub(in crate::gateway) async fn allowed_url(
    endpoint: &Endpoint,
    peer: EndpointId,
    local_relays: &[paxri_core::connection::RelayNodeStatus],
    url: &paxri_config::Url,
) -> bool {
    if !valid_url(url) {
        return false;
    }
    let key = paxri_config::relay_url_key(url);
    if local_relays
        .iter()
        .any(|node| paxri_config::relay_url_key(&node.url) == key)
        || endpoint
            .addr()
            .relay_urls()
            .any(|home| paxri_config::relay_url_key(home) == key)
    {
        return true;
    }
    endpoint.remote_info(peer).await.is_some_and(|info| {
        info.into_addrs().any(|addr| {
            matches!(addr.into_addr(), TransportAddr::Relay(home) if paxri_config::relay_url_key(&home) == key)
        })
    })
}

struct Packet {
    remote: CustomAddr,
    data: Vec<u8>,
}

#[derive(Debug)]
struct Destination {
    peer: EndpointId,
    url: paxri_config::Url,
    local_ip: Option<IpAddr>,
    local_if: Option<u64>,
    packets: mpsc::Sender<(Instant, Vec<u8>)>,
}

#[derive(Clone, Debug)]
pub(in crate::gateway) struct AuxRelay {
    routes: Arc<Mutex<BTreeMap<CustomAddr, Destination>>>,
    inbound: mpsc::Sender<Packet>,
    receiver: Arc<Mutex<mpsc::Receiver<Packet>>>,
    published: n0_watcher::Watchable<Vec<CustomAddr>>,
}

impl Default for AuxRelay {
    fn default() -> Self {
        Self::new()
    }
}

impl AuxRelay {
    pub(in crate::gateway) fn configured(
        config: &paxri_config::Native,
        relays: Option<&crate::relay::RelayPool>,
    ) -> Option<Self> {
        // RelayPool is the source of truth for --no-relay and an explicit empty relay list.
        (config.allow_multi_interface && relays.is_some()).then(Self::new)
    }

    pub(in crate::gateway) fn new() -> Self {
        let (inbound, receiver) = mpsc::channel(INBOUND_QUEUE);
        Self {
            routes: Default::default(),
            inbound,
            receiver: Arc::new(Mutex::new(receiver)),
            published: n0_watcher::Watchable::new(Vec::new()),
        }
    }

    pub(in crate::gateway) fn url(
        &self,
        peer: EndpointId,
        addr: &CustomAddr,
    ) -> Option<paxri_config::Url> {
        self.routes
            .lock()
            .expect("aux relay routes")
            .get(addr)
            .filter(|d| d.peer == peer)
            .map(|d| d.url.clone())
    }

    pub(in crate::gateway) fn local_ip(
        &self,
        peer: EndpointId,
        addr: &CustomAddr,
    ) -> Option<IpAddr> {
        self.routes
            .lock()
            .expect("aux relay routes")
            .get(addr)
            .filter(|d| d.peer == peer)
            .and_then(|d| d.local_ip)
    }

    pub(in crate::gateway) fn local_interface(
        &self,
        peer: EndpointId,
        addr: &CustomAddr,
    ) -> Option<u64> {
        self.routes
            .lock()
            .expect("aux relay routes")
            .get(addr)
            .filter(|d| d.peer == peer)
            .and_then(|d| d.local_if)
    }

    fn register(
        &self,
        peer: EndpointId,
        candidate: &RelayCandidate,
        local_ip: Option<IpAddr>,
        local_if: Option<u64>,
    ) -> Result<Route> {
        let addr = candidate.custom();
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE);
        let mut routes = self.routes.lock().expect("aux relay routes");
        let Entry::Vacant(entry) = routes.entry(addr.clone()) else {
            anyhow::bail!("duplicate auxiliary relay candidate");
        };
        entry.insert(Destination {
            peer,
            url: candidate.url.clone(),
            local_ip: local_ip.map(|ip| ip.to_canonical()),
            local_if,
            packets: tx,
        });
        Ok(Route {
            network: self.clone(),
            remote: addr,
            rx,
        })
    }

    /// Dial an ephemeral relay client bound to `interface` (a specific secondary physical NIC
    /// or the default system/bypass route when the peer has only one interface).
    pub(in crate::gateway) async fn connect(
        &self,
        url: paxri_config::Url,
        mut interface: InterfaceWatch,
        local_if: Option<u64>,
    ) -> Result<PendingAuxRelay> {
        ensure!(valid_url(&url), "invalid auxiliary relay URL");
        let selected = interface.current();
        let dial_interface = if local_if.is_some() {
            let selected = selected.context("secondary relay interface is unavailable")?;
            // Freeze the required binding for the dial. None on the original watch
            // means the interface disappeared, never permission to use the system route.
            InterfaceWatch::new(tokio::sync::watch::channel(Some(selected)).1)
        } else {
            interface.clone()
        };
        let secret = SecretKey::generate();
        let ephemeral_id = secret.public();
        let tls = CaTlsConfig::system().client_config(default_provider())?;
        let builder = ClientBuilder::new(RelayUrl::from(url.clone()), secret, DnsResolver::new())
            .tls_client_config(tls)
            .dial_interface(dial_interface);
        let connect = builder.connect();
        let client = tokio::select! {
            biased;
            _ = interface.changed() => {
                anyhow::bail!("auxiliary relay interface changed during connection");
            }
            result = connect => result,
        }
        .with_context(|| format!("connecting auxiliary relay {url}"))?;
        let (stream, sink) = client.split();
        let local_ip = stream.local_addr().map(|a| a.ip().to_canonical());
        let local = RelayCandidate::new(url, ephemeral_id)?;
        Ok(PendingAuxRelay {
            stream,
            sink,
            interface,
            local,
            local_ip,
            local_if,
        })
    }

    /// Validate end-to-end datagram exchange over the ephemeral relay pair, register its
    /// private custom address, and spawn background forwarding bound to [`AuxRelayHandle`].
    pub(in crate::gateway) async fn activate(
        &self,
        mut pending: PendingAuxRelay,
        peer_candidate: RelayCandidate,
        endpoint: Endpoint,
        aux_conn: Connection,
    ) -> Result<AuxRelayHandle> {
        ensure!(
            peer_candidate.valid()
                && peer_candidate.ephemeral_id != pending.local.ephemeral_id
                && paxri_config::relay_url_key(&peer_candidate.url)
                    == paxri_config::relay_url_key(&pending.local.url),
            "invalid peer auxiliary relay candidate"
        );
        let mut interface = pending.interface.clone();
        tokio::select! {
            biased;
            _ = interface.changed() => {
                anyhow::bail!("auxiliary relay interface changed before activation");
            }
            result = validate(
                &mut pending.stream,
                &mut pending.sink,
                peer_candidate.ephemeral_id,
            ) => result,
        }
        .with_context(|| format!("auxiliary relay challenge via {}", pending.local.url))?;
        let peer_id = aux_conn.remote_id();
        let route = self.register(peer_id, &peer_candidate, pending.local_ip, pending.local_if)?;
        let addr = peer_candidate.custom();
        let target = TransportAddr::Custom(addr.clone());
        let url = pending.local.url.clone();
        let local_if = pending.local_if;
        let withdraw_ep = endpoint.clone();
        let stream = pending.stream;
        let sink = pending.sink;
        let peer_ephemeral = peer_candidate.ephemeral_id;
        let task = tokio::spawn(async move {
            let reason = tokio::select! {
                res = forward(route, stream, sink, peer_ephemeral) => {
                    if let Err(err) = res {
                        log::debug!(target: "paxri_native::gateway::bulk", "auxiliary relay forward ended: {err:#}");
                    }
                    "forward ended"
                }
                _ = aux_conn.closed() => "auxiliary connection closed",
                _ = interface.changed() => "outbound interface changed",
            };
            if aux_conn.close_reason().is_none() && reason != "auxiliary connection closed" {
                aux_conn.close(0u32.into(), b"auxiliary relay carrier ended");
            }
            withdraw_ep.withdraw_remote_path(peer_id, target).await;
        });
        Ok(AuxRelayHandle {
            addr,
            url,
            local_if,
            task,
            endpoint,
            peer: peer_id,
        })
    }
}

pub(in crate::gateway) struct PendingAuxRelay {
    stream: ClientStream,
    sink: ClientSink,
    interface: InterfaceWatch,
    local: RelayCandidate,
    local_ip: Option<IpAddr>,
    local_if: Option<u64>,
}

impl PendingAuxRelay {
    pub(in crate::gateway) fn candidate(&self) -> RelayCandidate {
        self.local.clone()
    }
}

#[derive(Debug)]
pub(in crate::gateway) struct AuxRelayHandle {
    pub(in crate::gateway) addr: CustomAddr,
    pub(in crate::gateway) url: paxri_config::Url,
    pub(in crate::gateway) local_if: Option<u64>,
    task: tokio::task::JoinHandle<()>,
    endpoint: Endpoint,
    peer: EndpointId,
}

impl Drop for AuxRelayHandle {
    fn drop(&mut self) {
        self.task.abort();
        let endpoint = self.endpoint.clone();
        let peer = self.peer;
        let target = TransportAddr::Custom(self.addr.clone());
        tokio::spawn(async move {
            endpoint.withdraw_remote_path(peer, target).await;
        });
    }
}

struct Route {
    network: AuxRelay,
    remote: CustomAddr,
    rx: mpsc::Receiver<(Instant, Vec<u8>)>,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.network
            .routes
            .lock()
            .expect("aux relay routes")
            .remove(&self.remote);
    }
}

fn challenge() -> Result<[u8; 22]> {
    let mut packet = [0u8; 22];
    packet[..6].copy_from_slice(PROBE);
    getrandom::fill(&mut packet[6..])?;
    Ok(packet)
}

fn probe_reply(buf: &[u8]) -> Option<[u8; 22]> {
    let mut packet: [u8; 22] = buf.try_into().ok()?;
    if &packet[..6] != PROBE {
        return None;
    }
    packet[5] = 1;
    Some(packet)
}

async fn validate(
    stream: &mut ClientStream,
    sink: &mut ClientSink,
    peer_ephemeral: EndpointId,
) -> Result<()> {
    let ping = challenge()?;
    let mut expected = ping;
    expected[5] = 1;
    timeout(VALIDATE_TIMEOUT, async {
        let mut tick = interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    sink.send(ClientToRelayMsg::Datagrams {
                        dst_endpoint_id: peer_ephemeral,
                        datagrams: Datagrams::from(ping.to_vec()),
                    }).await?;
                }
                msg = stream.next() => {
                    match msg.context("auxiliary relay closed during challenge")?? {
                        RelayToClientMsg::Ping(data) => {
                            sink.send(ClientToRelayMsg::Pong(data)).await?;
                        }
                        RelayToClientMsg::Datagrams { remote_endpoint_id, datagrams }
                            if remote_endpoint_id == peer_ephemeral =>
                        {
                            let data = datagrams.contents.as_ref();
                            if data == expected {
                                return Ok(());
                            }
                            if let Some(reply) = probe_reply(data) {
                                sink.send(ClientToRelayMsg::Datagrams {
                                    dst_endpoint_id: peer_ephemeral,
                                    datagrams: Datagrams::from(reply.to_vec()),
                                }).await?;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .context("auxiliary relay challenge timed out")?
}

async fn forward(
    mut route: Route,
    mut stream: ClientStream,
    mut sink: ClientSink,
    peer_ephemeral: EndpointId,
) -> Result<()> {
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ClientToRelayMsg>(16);
    let sender = async {
        loop {
            let msg = tokio::select! {
                biased;
                ctrl = ctrl_rx.recv() => match ctrl {
                    Some(msg) => msg,
                    None => anyhow::bail!("auxiliary relay control closed"),
                },
                item = route.rx.recv() => match item {
                    Some((queued_at, data)) => {
                        if !route.rx.is_empty()
                            && Instant::now().saturating_duration_since(queued_at) > MAX_OUTBOUND_SOJOURN
                        {
                            continue;
                        }
                        ClientToRelayMsg::Datagrams {
                            dst_endpoint_id: peer_ephemeral,
                            datagrams: Datagrams::from(data),
                        }
                    }
                    None => anyhow::bail!("auxiliary relay route closed"),
                },
            };
            sink.send(msg).await?;
        }
    };
    let receiver = async {
        while let Some(item) = stream.next().await {
            match item? {
                RelayToClientMsg::Ping(data) => {
                    let _ = ctrl_tx.try_send(ClientToRelayMsg::Pong(data));
                }
                RelayToClientMsg::Datagrams {
                    remote_endpoint_id,
                    datagrams,
                } if remote_endpoint_id == peer_ephemeral => {
                    let raw = datagrams.contents.as_ref();
                    if raw.len() == 22 && raw.starts_with(b"PRLY1") {
                        if let Some(reply) = probe_reply(raw) {
                            let _ = ctrl_tx.try_send(ClientToRelayMsg::Datagrams {
                                dst_endpoint_id: peer_ephemeral,
                                datagrams: Datagrams::from(reply.to_vec()),
                            });
                        }
                        continue;
                    }
                    let stride = datagrams
                        .segment_size
                        .map(|s| usize::from(s.get()))
                        .unwrap_or(raw.len())
                        .max(1);
                    for chunk in raw.chunks(stride) {
                        if chunk.is_empty() {
                            continue;
                        }
                        let packet = Packet {
                            remote: route.remote.clone(),
                            data: chunk.to_vec(),
                        };
                        if let Err(mpsc::error::TrySendError::Closed(_)) =
                            route.network.inbound.try_send(packet)
                        {
                            anyhow::bail!("auxiliary relay endpoint closed");
                        }
                    }
                }
                _ => {}
            }
        }
        anyhow::bail!("auxiliary relay stream ended")
    };
    tokio::select! {
        res = sender => res,
        res = receiver => res,
    }
}

impl CustomTransport for AuxRelay {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}

impl CustomSender for AuxRelay {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        addr.id() == ID
    }

    fn poll_send(
        &self,
        _: &mut Context<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        tx: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let routes = self.routes.lock().expect("aux relay routes");
        if let Some(destination) = routes.get(dst) {
            let now = Instant::now();
            for segment in tx
                .contents
                .chunks(tx.segment_size.unwrap_or(tx.contents.len()).max(1))
            {
                if destination
                    .packets
                    .try_send((now, segment.to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    fn is_path_recoverable(&self, addr: &CustomAddr, local_addrs: &[IpAddr]) -> bool {
        let routes = self.routes.lock().expect("aux relay routes");
        let Some(destination) = routes.get(addr) else {
            return false;
        };
        super::turn::local_ip_recoverable(destination.local_ip, local_addrs)
    }
}

impl CustomEndpoint for AuxRelay {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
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
        let mut rx = self.receiver.lock().expect("aux relay inbound queue");
        let mut count = 0;
        while count < bufs.len() {
            match rx.poll_recv(cx) {
                Poll::Ready(Some(packet)) => {
                    let len = packet.data.len();
                    if len > bufs[count].len() {
                        continue;
                    }
                    bufs[count][..len].copy_from_slice(&packet.data);
                    infos[count] = RecvInfo::new(packet.remote, None);
                    metas[count] = Default::default();
                    metas[count].len = len;
                    metas[count].stride = len;
                    count += 1;
                }
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::other("auxiliary relay endpoint closed")));
                }
                Poll::Pending if count == 0 => return Poll::Pending,
                Poll::Pending => break,
            }
        }
        Poll::Ready(Ok(count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{RelayMode, endpoint::presets};
    use iroh_relay::{
        client::DialInterface,
        server::{RelayConfig, Server, ServerConfig},
    };
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::watch;

    type Binding = Option<Arc<dyn DialInterface>>;

    #[derive(Debug)]
    struct RecordingInterface {
        dns: DnsResolver,
        binds: AtomicUsize,
        remove_on_bind: Mutex<Option<watch::Sender<Binding>>>,
    }

    impl DialInterface for RecordingInterface {
        fn resolver(&self) -> &DnsResolver {
            &self.dns
        }

        fn bind(&self, _: &socket2::Socket, _: SocketAddr) -> io::Result<()> {
            self.binds.fetch_add(1, Ordering::Relaxed);
            if let Some(watch) = self.remove_on_bind.lock().unwrap().take() {
                watch.send_replace(None);
            }
            Ok(())
        }
    }

    fn recording_interface() -> (
        Arc<RecordingInterface>,
        watch::Sender<Binding>,
        InterfaceWatch,
    ) {
        let interface = Arc::new(RecordingInterface {
            dns: DnsResolver::new(),
            binds: AtomicUsize::new(0),
            remove_on_bind: Mutex::new(None),
        });
        let (tx, rx) = watch::channel(Some(interface.clone() as Arc<dyn DialInterface>));
        (interface, tx, InterfaceWatch::new(rx))
    }

    #[tokio::test]
    async fn vanished_pinned_relay_interface_does_not_fall_back_to_system() -> Result<()> {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await?;
        let url: paxri_config::Url =
            format!("http://{}", server.http_addr().unwrap()).parse()?;
        let aux = AuxRelay::new();
        let (recorder, iface_tx, pinned) = recording_interface();

        let healthy = timeout(
            Duration::from_secs(3),
            aux.connect(url.clone(), pinned.clone(), Some(42)),
        )
        .await??;
        assert_eq!(healthy.local_if, Some(42));
        assert_eq!(recorder.binds.load(Ordering::Relaxed), 1);
        drop(healthy);

        iface_tx.send_replace(None);
        let result = timeout(Duration::from_secs(3), aux.connect(url, pinned, Some(42))).await?;
        let allocated = result.is_ok();
        drop(result);
        server.shutdown().await?;
        assert!(
            !allocated,
            "a vanished pinned interface must not connect on the system route"
        );
        assert_eq!(recorder.binds.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn pinned_relay_interface_removal_during_dial_cancels_connection() -> Result<()> {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await?;
        let url: paxri_config::Url =
            format!("http://{}", server.http_addr().unwrap()).parse()?;
        let aux = AuxRelay::new();
        let (recorder, iface_tx, pinned) = recording_interface();
        *recorder.remove_on_bind.lock().unwrap() = Some(iface_tx);

        let result = timeout(Duration::from_secs(3), aux.connect(url, pinned, Some(42))).await?;
        let allocated = result.is_ok();
        drop(result);
        server.shutdown().await?;
        assert_eq!(recorder.binds.load(Ordering::Relaxed), 1);
        assert!(
            !allocated,
            "removing the pinned interface inside bind() must cancel the connection"
        );
        Ok(())
    }

    #[test]
    fn auxiliary_relay_respects_native_relay_disable_settings() -> Result<()> {
        let mut config = paxri_config::Native::default();
        let configured = |config: &paxri_config::Native, no_relay| {
            let relays = crate::relay::RelayPool::configured(
                config,
                no_relay,
                super::super::egress::Routes::default(),
            );
            AuxRelay::configured(config, relays.as_ref())
        };
        assert!(configured(&config, false).is_none());
        config.allow_multi_interface = true;
        assert!(configured(&config, false).is_some());
        assert!(configured(&config, true).is_none());
        config.relay_urls = Some(Vec::new());
        assert!(configured(&config, false).is_none());
        config.relay_urls = Some(vec!["https://private.example/".parse()?]);
        assert!(configured(&config, false).is_some());
        assert!(configured(&config, true).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn auxiliary_relay_urls_require_local_or_peer_routing_hints() -> Result<()> {
        use paxri_core::connection::RelayNodeStatus;

        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await?;
        let peer = SecretKey::generate().public();
        let stranger = SecretKey::generate().public();
        let local_url: paxri_config::Url = "https://local.example./".parse()?;
        let peer_url: paxri_config::Url = "https://peer.example/".parse()?;
        let unknown: paxri_config::Url = "https://unlisted.example/".parse()?;
        let local = vec![RelayNodeStatus {
            url: local_url,
            connected: false,
            checked_at_ms: None,
            rtt_ms: None,
            routes: None,
        }];
        // A configured/directory node remains eligible before its first latency measurement.
        assert!(allowed_url(&endpoint, peer, &local, &"https://local.example/".parse()?).await);
        assert!(!allowed_url(&endpoint, peer, &local, &unknown).await);

        endpoint
            .add_remote_hints(iroh::EndpointAddr::new(peer).with_relay_url(peer_url.clone().into()))
            .await;
        assert!(allowed_url(&endpoint, peer, &local, &peer_url).await);
        assert!(!allowed_url(&endpoint, stranger, &local, &peer_url).await);

        // Reject malformed offers even if the same URL somehow reaches a routing hint.
        for text in [
            "ftp://local.example/",
            "https://user:secret@local.example/",
            "https://local.example/#fragment",
        ] {
            let url: paxri_config::Url = text.parse()?;
            let rows = vec![RelayNodeStatus {
                url: url.clone(),
                ..local[0].clone()
            }];
            assert!(!allowed_url(&endpoint, peer, &rows, &url).await);
        }
        endpoint.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn auxiliary_relay_carries_authenticated_quic_path_with_ephemeral_keys() -> Result<()> {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await?;
        let url: paxri_config::Url = format!("http://{}", server.http_addr().unwrap()).parse()?;

        let aux_a = AuxRelay::new();
        let aux_b = AuxRelay::new();
        let bind = |aux: &AuxRelay| {
            Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .relay_mode(RelayMode::custom([RelayUrl::from(url.clone())]))
                .add_custom_transport(Arc::new(aux.clone()))
                .bind()
        };
        let (a, b) = tokio::try_join!(bind(&aux_a), bind(&aux_b))?;
        b.set_alpns(vec![b"aux-relay-test".to_vec()]);
        timeout(Duration::from_secs(8), async {
            tokio::join!(a.online(), b.online())
        })
        .await?;

        let (conn_a, conn_b) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(a.connect(b.addr(), b"aux-relay-test").await?) },
            async { Ok::<_, anyhow::Error>(b.accept().await.context("server closed")?.await?) }
        )?;
        let (binding_a, _iface_a, interface_a) = recording_interface();
        let (binding_b, _iface_b, interface_b) = recording_interface();
        let (pending_a, pending_b) = tokio::try_join!(
            aux_a.connect(url.clone(), interface_a, Some(10)),
            aux_b.connect(url.clone(), interface_b, Some(20)),
        )?;
        assert_eq!(binding_a.binds.load(Ordering::Relaxed), 1);
        assert_eq!(binding_b.binds.load(Ordering::Relaxed), 1);
        let cand_a = pending_a.candidate();
        let cand_b = pending_b.candidate();
        let (handle_a, handle_b) = tokio::try_join!(
            aux_a.activate(pending_a, cand_b, a.clone(), conn_a.clone()),
            aux_b.activate(pending_b, cand_a, b.clone(), conn_b.clone()),
        )?;
        let target = TransportAddr::Custom(handle_a.addr.clone());
        assert!(a.prefer_connection_path(&conn_a, target.clone()).await);
        timeout(Duration::from_secs(6), async {
            let mut updates = std::pin::pin!(conn_a.paths_stream());
            while let Some(paths) = updates.next().await {
                if paths
                    .iter()
                    .any(|p| p.is_selected() && p.remote_addr() == &target)
                {
                    return Ok(());
                }
            }
            anyhow::bail!("connection closed")
        })
        .await??;
        assert_eq!(aux_a.local_interface(b.id(), &handle_a.addr), Some(10));
        assert_eq!(aux_b.local_interface(a.id(), &handle_b.addr), Some(20));

        let (mut tx, mut rx) = conn_a.open_bi().await?;
        let echo = tokio::spawn(async move {
            let (mut tx, mut rx) = conn_b.accept_bi().await?;
            let mut buf = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut rx, &mut buf).await?;
            tokio::io::AsyncWriteExt::write_all(&mut tx, &buf).await?;
            tx.finish()?;
            let _ = tx.stopped().await;
            Ok::<_, anyhow::Error>(())
        });
        tokio::io::AsyncWriteExt::write_all(&mut tx, b"ping").await?;
        let mut reply = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut rx, &mut reply).await?;
        assert_eq!(&reply, b"ping");
        tx.finish()?;
        echo.await??;

        drop((handle_a, handle_b));
        a.close().await;
        b.close().await;
        server.shutdown().await?;
        Ok(())
    }
}
