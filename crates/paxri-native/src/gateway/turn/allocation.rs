//! A TURN allocation always relays UDP datagrams. The client-to-server leg can use TLS.
use crate::gateway::egress::{Reachability, Routes};
use super::credentials::{self, Credentials, Login};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use iroh_relay::client::InterfaceWatch;
use paxri_config::{
    Url,
    nodes::{DirectoryStatus, TurnEndpoint, TurnTransport},
};
use std::{collections::BTreeMap, fmt};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf},
    net::{UdpSocket, lookup_host},
    sync::Mutex,
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};
use tokio_rustls::rustls::ClientConfig as TlsConfig;
use turn::client::{Client, ClientConfig};
use webrtc_util::Conn;

pub(super) type Socket = Arc<dyn Conn + Send + Sync>;

#[derive(Clone, Default)]
pub(super) struct Servers {
    pub urls: Option<Vec<Url>>,
    pub directory: Option<watch::Receiver<DirectoryStatus>>,
    pub routes: Routes,
    #[cfg(test)]
    pub test_interface: Option<InterfaceWatch>,
    pub(super) probes: watch::Sender<paxri_core::connection::TurnProbes>,
    #[cfg(test)]
    local: BTreeMap<Url, Login>,
    #[cfg(test)]
    pub test_tls: Option<Arc<TlsConfig>>,
    #[cfg(test)]
    pub fixture: bool,
}

impl fmt::Debug for Servers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TURN servers")
    }
}

impl Servers {
    pub(super) fn configured(
        config: &paxri_config::turn::TurnSettings,
        directory: watch::Receiver<DirectoryStatus>,
        routes: Routes,
    ) -> Self {
        Self {
            urls: config.urls.clone(),
            directory: Some(directory),
            routes,
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub(super) fn with_fixture_login(mut self, name: &str) -> Self {
        for ep in self.endpoints() {
            self.local.insert(
                ep.url(),
                Login {
                    credentials: Credentials {
                        username: name.into(),
                        credential: "fixture-secret".into(),
                    },
                    expires_at: paxri_core::connection::unix_time_ms() + 3600_000,
                },
            );
        }
        self
    }

    #[cfg(test)]
    pub(super) fn fixture(udp: &[u16], tls: Option<u16>, roots: Option<Arc<TlsConfig>>) -> Self {
        let mut urls: Vec<Url> = udp
            .iter()
            .map(|p| format!("turn:localhost:{p}").parse().unwrap())
            .collect();
        urls.extend(tls.map(|p| format!("turns:localhost:{p}").parse().unwrap()));
        Self {
            urls: Some(urls),
            test_tls: roots,
            fixture: true,
            ..Default::default()
        }
    }

    pub(super) fn selected_urls(&self) -> Vec<Url> {
        self.urls.clone().unwrap_or_else(|| {
            self.directory
                .as_ref()
                .map(|d| d.borrow().turn.clone())
                .unwrap_or_default()
        })
    }

    fn endpoints(&self) -> Vec<TurnEndpoint> {
        self.selected_urls()
            .iter()
            .filter_map(|u| TurnEndpoint::parse(u).ok())
            .collect()
    }

    pub(super) fn can_allocate(&self, mut eligible: impl FnMut(&Url) -> bool) -> bool {
        #[cfg(test)]
        if !self.local.is_empty() {
            return self.local.keys().any(eligible);
        }
        let endpoints = self.endpoints();
        self.directory.as_ref().is_some_and(|d| {
            let state = d.borrow();
            endpoints
                .iter()
                .any(|ep| state.turn_credentials.contains_key(&ep.url()) && eligible(&ep.url()))
        })
    }
}

// Cancellation during setup must also stop the TURN library's background reader.
pub(super) struct ClientGuard {
    pub(super) client: Client,
    relay: Option<Socket>,
    pub(super) local: Option<SocketAddr>,
    pub(super) server: SocketAddr,
}
impl Drop for ClientGuard {
    fn drop(&mut self) {
        let client = self.client.clone();
        let relay = self.relay.take();
        tokio::spawn(async move {
            if let Some(socket) = relay {
                let _ = timeout(Duration::from_secs(2), socket.close()).await;
            }
            let _ = client.close().await;
        });
    }
}

pub(super) struct Allocation {
    pub endpoint: TurnEndpoint,
    pub socket: Socket,
    pub(super) client: ClientGuard,
    pub interface: InterfaceWatch,
    expires_at: i64,
}

impl Allocation {
    pub(super) fn renew_after(&self) -> Duration {
        const MAX_RENEWAL_LEAD: Duration = Duration::from_secs(120);
        const RENEWAL_LEAD_DIVISOR: u32 = 10;
        let remaining = Duration::from_millis(
            self.expires_at
                .saturating_sub(paxri_core::connection::unix_time_ms())
                .max(0) as u64,
        );
        remaining.saturating_sub((remaining / RENEWAL_LEAD_DIVISOR).min(MAX_RENEWAL_LEAD))
    }
}

impl Servers {
    pub async fn allocate(&self, paired_rtt: impl FnMut(&Url) -> Option<Duration>) -> Result<Allocation> {
        self.allocate_with_interface(paired_rtt, None).await
    }

    pub async fn allocate_with_interface(
        &self,
        mut paired_rtt: impl FnMut(&Url) -> Option<Duration>,
        interface_override: Option<InterfaceWatch>,
    ) -> Result<Allocation> {
        let mut endpoints = self.endpoints();
        if let Some(watch) = &interface_override {
            // Never rank a pinned auxiliary carrier by the system/default route's
            // RTT. TCP, TLS and UDP to the same host are independent URLs.
            if let Some(interface) = self.routes.physical_for_watch(watch.clone()) {
                endpoints.sort_by_cached_key(|ep| interface.node_reachability(&ep.url()).rank());
            }
        } else {
            super::probes::rank(
                &mut endpoints,
                &self.probes.borrow(),
                paxri_core::connection::unix_time_ms(),
            );
            // Shared nodes with two fresh legs get the first attempts on primary.
            endpoints.sort_by_cached_key(|ep| paired_rtt(&ep.url()).unwrap_or(Duration::MAX));
        }
        #[cfg(test)]
        if !self.local.is_empty() {
            return self
                .try_servers(
                    endpoints.into_iter().enumerate().collect(),
                    &self.local,
                    interface_override,
                )
                .await;
        }
        let mut by_directory: BTreeMap<Url, Vec<(usize, TurnEndpoint)>> = BTreeMap::new();
        if let Some(directory) = &self.directory {
            let state = directory.borrow();
            let eligible = endpoints.into_iter().filter_map(|ep| {
                state
                    .turn_credentials
                    .get(&ep.url())
                    .map(|issuer| (issuer, ep))
            });
            for (priority, (issuer, ep)) in eligible.enumerate() {
                by_directory
                    .entry(issuer.clone())
                    .or_default()
                    .push((priority, ep));
            }
        }
        let http = crate::directory::http()?;
        let mut groups = JoinSet::new();
        for (issuer, servers) in by_directory {
            let network = self.clone();
            let http = http.clone();
            let interface_override = interface_override.clone();
            groups.spawn(async move {
                let allowed = servers.iter().map(|(_, ep)| ep.url()).collect::<Vec<_>>();
                let logins = credentials::fetch(&http, issuer, &allowed).await?;
                network
                    .try_servers(servers, &logins, interface_override)
                    .await
            });
        }
        let mut last_error = None;
        while let Some(result) = groups.join_next().await {
            match result {
                Ok(Ok(allocation)) => return Ok(allocation),
                Ok(Err(err)) => last_error = Some(err),
                Err(err) => last_error = Some(err.into()),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("no eligible TURN servers")))
            .context("no directory provided a usable TURN allocation")
    }

    async fn try_servers(
        &self,
        endpoints: Vec<(usize, TurnEndpoint)>,
        logins: &BTreeMap<Url, Login>,
        interface_override: Option<InterfaceWatch>,
    ) -> Result<Allocation> {
        let mut attempts = JoinSet::new();
        // Start the stagger after this issuer responds, even when fetching its logins was slow.
        let start = Instant::now();
        for (priority, ep) in endpoints {
            let Some(login) = logins.get(&ep.url()).cloned() else {
                continue;
            };
            let servers = self.clone();
            let interface_override = interface_override.clone();
            let delay = Duration::from_millis(250 * priority as u64);
            attempts.spawn(async move {
                sleep_until(start + delay.min(Duration::from_secs(2))).await;
                let allocated = servers
                    .allocate_one(&ep, login, interface_override)
                    .await
                    .with_context(|| format!("TURN allocation via {}", ep.url()))?;
                log::debug!(
                    "TURN allocation ready over {:?} port {}",
                    ep.transport,
                    ep.port
                );
                Ok::<_, anyhow::Error>(allocated)
            });
        }
        timeout(Duration::from_secs(10), async {
            let mut last_error = None;
            while let Some(result) = attempts.join_next().await {
                match result {
                    Ok(Ok(allocation)) => return Ok(allocation),
                    Ok(Err(err)) => last_error = Some(err),
                    Err(err) => last_error = Some(err.into()),
                }
            }
            Err(last_error.unwrap_or_else(|| anyhow!("no eligible TURN logins")))
                .context("TURN servers unavailable")
        })
        .await?
    }

    async fn allocate_one(
        &self,
        ep: &TurnEndpoint,
        login: Login,
        interface_override: Option<InterfaceWatch>,
    ) -> Result<Allocation> {
        let pinned = interface_override.is_some();
        let mut interface = interface_override.unwrap_or_else(|| self.routes.selected(&ep.url()));
        #[cfg(test)]
        if !pinned && let Some(fixed) = &self.test_interface {
            interface = fixed.clone();
        }
        let physical = if pinned {
            self.routes.physical_for_watch(interface.clone())
        } else {
            None
        };
        let selected = interface.current();
        let dial_interface = if pinned {
            let selected = selected.context("secondary TURN interface is unavailable")?;
            // The dial must use this binding even if the live watch becomes None before
            // open_client reads it. Keep the live watch solely for cancellation/lifetime.
            InterfaceWatch::new(watch::channel(Some(selected)).1)
        } else {
            interface.clone()
        };
        let allocate = async {
            let mut client = self.open_client(ep, login.credentials, dial_interface).await?;
            let socket: Socket = Arc::new(client.client.allocate().await?);
            client.relay = Some(socket.clone());
            Ok::<_, anyhow::Error>((client, socket))
        };
        let result = tokio::select! {
            biased;
            _ = interface.changed() => anyhow::bail!("TURN interface changed during allocation"),
            result = allocate => result,
        };
        if let Some(physical) = physical {
            physical.record_node(ep.url(), if result.is_ok() {
                Reachability::Reachable(None)
            } else {
                Reachability::Failed
            });
        }
        let (client, socket) = result?;
        Ok(Allocation {
            endpoint: ep.clone(),
            socket,
            client,
            interface,
            expires_at: login.expires_at,
        })
    }

    pub(super) async fn open_client(
        &self,
        ep: &TurnEndpoint,
        credentials: Credentials,
        mut interface: InterfaceWatch,
    ) -> Result<ClientGuard> {
        let (carrier, remote): (Socket, SocketAddr) = if ep.transport == TurnTransport::Udp {
            udp_carrier(ep, interface.current()).await?
        } else {
            let target = ep.stream_url().context("invalid TURN carrier address")?;
            let (stream, local, remote) = iroh_relay::client::connect_carrier(target,
                iroh::dns::DnsResolver::new(), (*self.tls_config()?).clone(), interface).await?;
            (Arc::new(Framed::new(stream, local, remote)), remote)
        };
        let client = ClientGuard {
            local: carrier.local_addr().ok(),
            server: remote,
            client: Client::new(ClientConfig {
                stun_serv_addr: remote.to_string(),
                turn_serv_addr: remote.to_string(),
                username: credentials.username,
                password: credentials.credential,
                realm: String::new(),
                software: String::new(),
                rto_in_ms: 200,
                conn: carrier,
                vnet: None,
            })
            .await?,
            relay: None,
        };
        client.client.listen().await?;
        Ok(client)
    }

    fn tls_config(&self) -> Result<Arc<TlsConfig>> {
        #[cfg(test)]
        if let Some(tls) = &self.test_tls {
            return Ok(tls.clone());
        }
        Ok(Arc::new(
            iroh_relay::tls::CaTlsConfig::system()
                .client_config(iroh_relay::tls::default_provider())?,
        ))
    }
}

async fn udp_carrier(
    ep: &TurnEndpoint, route: Option<Arc<dyn iroh_relay::client::DialInterface>>,
) -> Result<(Socket, SocketAddr)> {
    let host = ep.host.trim_matches(['[', ']']);
    let mut addresses: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, ep.port)]
    } else if let Some(route) = &route && host != "localhost" {
        route.resolver().lookup_ipv4_ipv6_staggered(host, Duration::from_secs(3), &[100])
            .await?.map(|ip| SocketAddr::new(ip, ep.port)).collect()
    } else {
        lookup_host((host, ep.port)).await?.collect()
    };
    addresses.sort_by_key(SocketAddr::is_ipv6);
    let mut last_error = None;
    for remote in addresses {
        let open = async {
            let local = if remote.is_ipv4() { IpAddr::V4(Ipv4Addr::UNSPECIFIED) }
                else { IpAddr::V6(Ipv6Addr::UNSPECIFIED) };
            let udp = UdpSocket::bind((local, 0)).await?;
            if let Some(route) = &route { route.bind(&socket2::SockRef::from(&udp), remote)?; }
            udp.connect(remote).await?;
            Ok::<_, io::Error>(udp)
        };
        match open.await {
            Ok(udp) => return Ok((Arc::new(udp), remote)),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.map(anyhow::Error::from).unwrap_or_else(|| anyhow!("TURN server has no address")))
}

// RFC 8656 §11.5. A TLS read can contain a partial frame or several frames.
pub(super) struct Framed<S> {
    reader: Mutex<ReadHalf<S>>,
    writer: Mutex<WriteHalf<S>>,
    local: SocketAddr,
    remote: SocketAddr,
}

impl<S: AsyncRead + AsyncWrite> Framed<S> {
    pub fn new(stream: S, local: SocketAddr, remote: SocketAddr) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            local,
            remote,
        }
    }
}

fn frame_size(header: &[u8]) -> io::Result<usize> {
    if header.len() >= 4 {
        let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
        match header[0] >> 6 {
            0 if len % 4 == 0 => return Ok(20 + len),
            1 => return Ok(4 + len.next_multiple_of(4)),
            _ => {}
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid TURN stream frame",
    ))
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static> Conn for Framed<S> {
    async fn connect(&self, addr: SocketAddr) -> webrtc_util::Result<()> {
        if addr != self.remote {
            return Err(io::Error::other("unexpected TURN server").into());
        }
        Ok(())
    }
    async fn recv(&self, buf: &mut [u8]) -> webrtc_util::Result<usize> {
        let mut reader = self.reader.lock().await;
        let mut header = [0; 4];
        reader.read_exact(&mut header).await?;
        let n = frame_size(&header)?;
        if n > buf.len() {
            return Err(io::Error::other("oversized TURN frame").into());
        }
        buf[..4].copy_from_slice(&header);
        reader.read_exact(&mut buf[4..n]).await?;
        Ok(n)
    }
    async fn recv_from(&self, buf: &mut [u8]) -> webrtc_util::Result<(usize, SocketAddr)> {
        Ok((self.recv(buf).await?, self.remote))
    }
    async fn send(&self, buf: &[u8]) -> webrtc_util::Result<usize> {
        let size = frame_size(buf)?;
        let unpadded_channel =
            buf[0] >> 6 == 1 && buf.len() == 4 + usize::from(u16::from_be_bytes([buf[2], buf[3]]));
        if buf.len() != size && !unpadded_channel {
            return Err(io::Error::other("invalid TURN frame length").into());
        }
        let mut writer = self.writer.lock().await;
        writer.write_all(buf).await?;
        if size > buf.len() {
            writer.write_all(&[0; 3][..size - buf.len()]).await?;
        }
        writer.flush().await?;
        Ok(buf.len())
    }
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> webrtc_util::Result<usize> {
        self.connect(addr).await?;
        self.send(buf).await
    }
    fn local_addr(&self) -> webrtc_util::Result<SocketAddr> {
        Ok(self.local)
    }
    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.remote)
    }
    async fn close(&self) -> webrtc_util::Result<()> {
        Ok(self.writer.lock().await.shutdown().await?)
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}
