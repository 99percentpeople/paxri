//! Choose a home relay using the same authenticated transport that carries data.
use anyhow::{Context, Result};
use crate::gateway::egress::Routes;
use futures_util::{SinkExt, StreamExt};
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey, Watcher, dns::DnsResolver};
use iroh_relay::{
    client::{ClientBuilder, InterfaceWatch},
    protos::relay::{ClientToRelayMsg, RelayToClientMsg},
    tls::{CaTlsConfig, default_provider},
};
use paxri_core::connection::{RelayNodeStatus, unix_time_ms};
use std::{collections::{BTreeMap, BTreeSet}, time::Duration};
use tokio::sync::watch;
use tokio::{
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const RECHECK: Duration = Duration::from_secs(300);
const RETRY: Duration = Duration::from_secs(10);

async fn measure(url: RelayUrl, dns: DnsResolver, key: SecretKey, interface: InterfaceWatch) -> Result<Duration> {
    let tls = CaTlsConfig::system().client_config(default_provider())?;
    let mut client = ClientBuilder::new(url, key, dns)
        .tls_client_config(tls)
        .dial_interface(interface)
        .connect()
        .await?;
    let mut samples = [Duration::ZERO; 3];
    for (i, sample) in samples.iter_mut().enumerate() {
        let token = (i as u64).to_be_bytes();
        let start = Instant::now();
        client.send(ClientToRelayMsg::Ping(token)).await?;
        loop {
            match client.next().await.context("Relay closed before pong")?? {
                RelayToClientMsg::Pong(data) if data == token => break,
                RelayToClientMsg::Ping(data) => client.send(ClientToRelayMsg::Pong(data)).await?,
                _ => {}
            }
        }
        *sample = start.elapsed();
    }
    samples.sort_unstable();
    Ok(samples[0])
}

async fn latencies(map: &RelayMap, dns: DnsResolver, routes: &Routes) -> BTreeMap<RelayUrl, Duration> {
    let mut probes = JoinSet::new();
    // A probe must never displace the real gateway's registration at a relay.
    for url in map.urls::<Vec<_>>() {
        let dns = dns.clone();
        let routes = routes.clone();
        probes.spawn(async move {
            let rtt = routes.measure(&url, |interface| {
                let attempt = measure(url.clone(), dns.clone(), SecretKey::generate(), interface);
                async move { timeout(PROBE_TIMEOUT, attempt).await.ok()?.ok() }
            }).await?;
            Some((url, rtt))
        });
    }
    let mut times = BTreeMap::new();
    while let Some(result) = probes.join_next().await {
        if let Ok(Some((url, duration))) = result {
            times.insert(url, duration);
        }
    }
    times
}

fn fastest(times: &BTreeMap<RelayUrl, Duration>, current: Option<&RelayUrl>) -> Option<RelayUrl> {
    let (best, rtt) = times.iter().min_by_key(|(_, rtt)| *rtt)?;
    if let Some(current) = current
        && times
            .get(current)
            .is_some_and(|old| *old <= *rtt + (*rtt / 10).max(Duration::from_millis(5)))
    {
        return Some(current.clone());
    }
    Some(best.clone())
}

pub(crate) struct RelayPool {
    pub(crate) routes: Routes,
    candidates: RelayMap,
    selected: Option<RelayUrl>,
}

impl RelayPool {
    pub(crate) fn discovery(&self) -> iroh::endpoint::NetReportConfig {
        let mut config = iroh::endpoint::NetReportConfig::default();
        config.qad_servers = Some(self.candidates.clone());
        config
    }

    pub(crate) fn configured(config: &paxri_config::Native, no_relay: bool, routes: Routes) -> Option<Self> {
        if no_relay {
            return None;
        }
        let candidates = match config.configured_relays() {
            None => RelayMode::Default.relay_map(),
            Some([]) => return None,
            Some(urls) => Self::map(urls),
        };
        Some(Self { candidates, selected: None, routes })
    }

    fn map(urls: &[paxri_config::Url]) -> RelayMap {
        let defaults = RelayMode::Default.relay_map().relays::<Vec<_>>();
        RelayMap::from_iter(urls.iter().map(|url| {
            defaults.iter().find(|n| paxri_config::relay_url_key(&n.url) == paxri_config::relay_url_key(url))
                .map(|n| (**n).clone())
                .unwrap_or_else(|| iroh_relay::RelayConfig::from(RelayUrl::from(url.clone())))
        }))
    }

    pub(crate) fn uses_public_relay(&self) -> bool {
        let defaults = RelayMode::Default.relay_map();
        self.candidates
            .urls::<Vec<_>>()
            .iter()
            .any(|url| defaults.get(url).is_some())
    }

    pub(crate) async fn rank(&mut self) {
        let times = latencies(&self.candidates, DnsResolver::new(), &self.routes).await;
        self.selected = fastest(&times, None);
    }

    pub(crate) fn mode(&self) -> RelayMode {
        self.selected.clone().map_or_else(
            // Removing standby relays from the endpoint must leave them available for the next probe.
            || RelayMode::Custom(self.candidates.relays::<Vec<_>>().into_iter().collect()),
            |url| RelayMode::custom([url]),
        )
    }

    async fn sync_home_relays(&self, ep: &Endpoint, installed: &mut BTreeSet<RelayUrl>) {
        let mut desired = BTreeSet::new();
        for relay in self.candidates.relays::<Vec<_>>() {
            if self.selected.as_ref().is_some_and(|home| home != &relay.url) { continue; }
            desired.insert(relay.url.clone());
            if !installed.contains(&relay.url) {
                ep.insert_relay(relay.url.clone(), relay).await;
            }
        }
        for old in installed.difference(&desired) {
            ep.remove_relay(old).await;
        }
        *installed = desired;
    }

    #[cfg(test)]
    pub(crate) fn monitor(self, ep: Endpoint) -> watch::Sender<Vec<RelayNodeStatus>> {
        self.monitor_directory(ep, None)
    }

    pub(crate) fn monitor_directory(
        mut self,
        ep: Endpoint,
        mut directory: Option<watch::Receiver<paxri_config::nodes::DirectoryStatus>>,
    ) -> watch::Sender<Vec<RelayNodeStatus>> {
        let defaults: Vec<paxri_config::Url> = self.candidates.urls::<Vec<_>>()
            .into_iter().map(Into::into).collect();
        let rows = watch::Sender::new(
            defaults.iter().cloned()
                .map(|url| RelayNodeStatus {
                    url,
                    connected: false,
                    checked_at_ms: None,
                    rtt_ms: None,
                    routes: None,
                })
                .collect::<Vec<_>>(),
        );
        let updates = rows.clone();
        tokio::spawn(async move {
            let mut status = ep.home_relay_status();
            let mark_connected = |items: &[iroh::endpoint::RelayStatus]| {
                updates.send_if_modified(|nodes| {
                    let mut changed = false;
                    for node in nodes {
                        let active = items
                            .iter()
                            .any(|item| **item.url() == node.url && item.is_connected());
                        changed |= node.connected != active;
                        node.connected = active;
                    }
                    changed
                });
            };
            let mut interfaces = ep.watch_network_interfaces();
            let mut last_network = interfaces.get();
            let mut egress = self.routes.changes();
            let mut reports = ep.net_report();
            let mut last_observations = None;
            let mut rank_now = self.selected.is_none();
            let mut installed = self.mode().relay_map().urls::<BTreeSet<_>>();
            if self.selected.is_some() {
                ep.try_home_relays().await;
            }
            if let Some(rx) = &mut directory { rx.mark_changed(); }
            loop {
                // get() also acknowledges changes that arrived during the latency probes.
                let home = status.get();
                mark_connected(&home);
                let connected =
                    |items: &[iroh::endpoint::RelayStatus]| items.iter().any(|r| r.is_connected());
                let mut deadline = if std::mem::take(&mut rank_now) {
                    Instant::now()
                } else {
                    Instant::now()
                        + if connected(&home) {
                            RECHECK
                        } else {
                            RETRY
                        }
                };
                loop {
                    tokio::select! {
                        _ = ep.closed() => return,
                        _ = sleep_until(deadline) => break,
                        _ = Routes::changed(&mut egress) => break,
                        update = async {
                            match &mut directory {
                                Some(rx) => rx.changed().await.map(|()| rx.borrow_and_update().relays.clone()).ok(),
                                None => std::future::pending().await,
                            }
                        } => {
                            let Some(extra) = update else { directory = None; continue };
                            let mut urls = defaults.clone();
                            paxri_config::nodes::NodeList::Relays.extend(&mut urls, &extra);
                            let next = Self::map(&urls);
                            if next.urls::<Vec<_>>() == self.candidates.urls::<Vec<_>>() { continue; }
                            let previous_nodes = self.candidates.urls::<Vec<_>>();
                            // NetReportConfig holds the same map for UDP address discovery.
                            self.candidates.extend(&next);
                            for old in &previous_nodes {
                                if !next.contains(old) { self.candidates.remove(old); }
                            }
                            let online = status.get().iter().any(|s| s.is_connected() && next.contains(s.url()));
                            if !online || self.selected.as_ref().is_some_and(|url| !next.contains(url)) {
                                self.selected = None;
                            }
                            self.sync_home_relays(&ep, &mut installed).await;
                            if !online {
                                ep.try_home_relays().await;
                            }
                            updates.send_modify(|rows| {
                                let old = std::mem::take(rows);
                                *rows = self.candidates.urls::<Vec<_>>().into_iter().map(|url| {
                                    old.iter().find(|r| r.url == *url).cloned().unwrap_or(RelayNodeStatus {
                                        url: url.into(), connected: false, checked_at_ms: None, rtt_ms: None, routes: None,
                                    })
                                }).collect();
                            });
                            break;
                        }
                        update = interfaces.updated() => match update {
                            Ok(state) => {
                                let major = state.is_major_change(&last_network);
                                last_network = state;
                                if major {
                                    deadline = deadline.min(Instant::now() + Duration::from_secs(1));
                                }
                            }
                            Err(_) => return,
                        },
                        update = reports.updated() => {
                            let Ok(report) = update else { return };
                            if let Some(report) = report {
                                let v4 = report.observed_udp_addresses.keys().filter(|ip| ip.is_ipv4()).count();
                                let v6 = report.observed_udp_addresses.len() - v4;
                                let observations = (v4, report.mapping_varies_by_dest_ipv4, v6, report.mapping_varies_by_dest_ipv6);
                                if last_observations != Some(observations) {
                                    let mapping = |v| match v { Some(true) => "varies", Some(false) => "consistent", None => "unknown" };
                                    eprintln!("UDP discovery: IPv4 observers={v4} mapping={}, IPv6 observers={v6} mapping={}", mapping(observations.1), mapping(observations.3));
                                    last_observations = Some(observations);
                                }
                            }
                        }
                        change = status.updated() => match change {
                            Ok(items) => {
                                mark_connected(&items);
                                if !connected(&items) { deadline = deadline.min(Instant::now() + RETRY); }
                            }
                            Err(_) => return,
                        },
                    }
                }
                let Ok(dns) = ep.dns_resolver() else { return };
                let times = tokio::select! {
                    _ = ep.closed() => return,
                    times = latencies(&self.candidates, dns.clone(), &self.routes) => times,
                };
                let checked_at = unix_time_ms();
                updates.send_modify(|nodes| {
                    for node in nodes {
                        node.checked_at_ms = Some(checked_at);
                        node.routes = self.routes.rtts(&node.url);
                        node.rtt_ms = times
                            .get(&RelayUrl::from(node.url.clone()))
                            .map(|rtt| rtt.as_millis() as u64);
                    }
                });
                let next = fastest(&times, self.selected.as_ref());
                if next != self.selected {
                    if let Some(url) = &next {
                        eprintln!("Relay {url} selected ({:.0} ms min ping)", times[url].as_secs_f64() * 1000.);
                    }
                    self.selected = next;
                    self.sync_home_relays(&ep, &mut installed).await;
                }
                // A missing RTT does not rule out an authenticated connection via a proxy.
                // The endpoint reuses a connected home and only dials from its current map.
                ep.try_home_relays().await;
            }
        });
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefer_lowest_measured_rtt_and_recover_from_loss() {
        let a: RelayUrl = "https://a.example".parse().unwrap();
        let b: RelayUrl = "https://b.example".parse().unwrap();
        let mut times = BTreeMap::from([
            (a.clone(), Duration::from_millis(195)),
            (b.clone(), Duration::from_millis(150)),
        ]);
        assert_eq!(fastest(&times, Some(&a)), Some(b.clone()));
        times.insert(a.clone(), Duration::from_millis(155));
        assert_eq!(fastest(&times, Some(&a)), Some(a.clone()));
        times.remove(&a);
        assert_eq!(fastest(&times, Some(&a)), Some(b));
        assert_eq!(fastest(&BTreeMap::new(), Some(&a)), None);
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn independent_udp_observers_share_the_data_socket_and_preserve_home() -> Result<()> {
        use iroh::endpoint::presets;
        use iroh_relay::{
            RelayConfig, RelayQuicConfig,
            server::{self, CertConfig, QuicConfig, Server, ServerConfig, TlsConfig},
        };
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use tokio::net::UdpSocket;
        async fn observer(ip: Ipv4Addr) -> Result<(Server, RelayConfig)> {
            let (_, server_config) = server::testing::self_signed_tls_certs_and_config();
            let mut relay = server::RelayConfig::new((ip, 0));
            relay.tls = Some(TlsConfig::new(
                (ip, 0),
                CertConfig::Manual { server_config },
            ));
            let mut config = ServerConfig::default();
            config.relay = Some(relay);
            config.quic = Some(QuicConfig::new((ip, 0)));
            let server = Server::spawn(config).await?;
            let url = format!("https://{}", server.https_addr().unwrap()).parse()?;
            let qad = Some(RelayQuicConfig::new(server.quic_addr().unwrap().port()));
            Ok((server, RelayConfig::new(url, qad)))
        }
        let home_ip = Ipv4Addr::LOCALHOST;
        let other_ip = Ipv4Addr::new(127, 0, 0, 2);
        let (home_server, home) = observer(home_ip).await?;
        let (other_server, other) = observer(other_ip).await?;
        let blocked = UdpSocket::bind((home_ip, 0)).await?;
        // Translate the source port only for the second destination. The actual QAD
        // exchange and its authenticated address report pass through unchanged.
        let inside = UdpSocket::bind((other_ip, 0)).await?;
        let outside = UdpSocket::bind((home_ip, 0)).await?;
        let translated = outside.local_addr()?;
        let router_port = inside.local_addr()?.port();
        outside.connect(other_server.quic_addr().unwrap()).await?;
        let router = tokio::spawn(async move {
            let mut peer: Option<SocketAddr> = None;
            let mut outgoing = vec![0; 65_535];
            let mut incoming = vec![0; 65_535];
            loop {
                tokio::select! {
                    result = inside.recv_from(&mut outgoing) => {
                        let (len, source) = result.unwrap();
                        peer = Some(source);
                        outside.send(&outgoing[..len]).await.unwrap();
                    }
                    result = outside.recv(&mut incoming) => {
                        let len = result.unwrap();
                        if let Some(peer) = peer { inside.send_to(&incoming[..len], peer).await.unwrap(); }
                    }
                }
            }
        });
        for expected_variation in [Some(false), Some(true), None] {
            let mut primary = home.clone();
            let mut secondary = other.clone();
            match expected_variation {
                None => primary.quic = Some(RelayQuicConfig::new(blocked.local_addr()?.port())),
                Some(true) => secondary.quic = Some(RelayQuicConfig::new(router_port)),
                Some(false) => {}
            }
            let ranked = RelayPool {
                routes: Default::default(),
                candidates: RelayMap::from_iter([primary.clone(), secondary]),
                selected: Some(home.url.clone()),
            };
            let ep = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Custom(RelayMap::from(primary)))
                .net_report_config(ranked.discovery())
                .ca_tls_config(CaTlsConfig::insecure_skip_verify())
                .bind()
                .await?;
            timeout(Duration::from_secs(14), ep.online()).await?;
            let report = timeout(Duration::from_secs(14), ep.net_report().initialized()).await?;
            let observed = &report.observed_udp_addresses;
            let port = ep
                .bound_sockets()
                .into_iter()
                .find(|a| a.is_ipv4())
                .unwrap()
                .port();
            assert_eq!(
                observed.get(&IpAddr::V4(home_ip)).map(SocketAddr::port),
                expected_variation.map(|_| port),
                "{report:?}"
            );
            let secondary = observed[&IpAddr::V4(other_ip)];
            if expected_variation == Some(true) {
                assert_eq!(secondary, translated);
                assert_ne!(secondary.port(), port);
            } else {
                assert_eq!(secondary.port(), port);
            }
            assert_eq!(report.mapping_varies_by_dest_ipv4, expected_variation);
            assert_eq!(report.preferred_relay.as_ref(), Some(&home.url));
            assert_eq!(ep.addr().relay_urls().collect::<Vec<_>>(), vec![&home.url]);
            ep.close().await;
        }
        router.abort();
        home_server.shutdown().await?;
        other_server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn home_dials_reuse_the_issuers_authenticated_connection() -> Result<()> {
        use iroh_relay::server::{Access, AccessControl, ClientRequest, RelayConfig, Server, ServerConfig};
        use std::{net::Ipv4Addr, sync::{Arc, atomic::{AtomicUsize, Ordering}}};
        use tokio::sync::Notify;

        #[derive(Debug)]
        struct Admission {
            issuer: iroh::EndpointId,
            attempts: AtomicUsize,
            requested: Notify,
            allow: Notify,
        }
        impl AccessControl for Admission {
            async fn on_connect(&self, req: &ClientRequest) -> Access {
                if req.endpoint_id() != self.issuer {
                    return Access::Deny { reason: None };
                }
                self.attempts.fetch_add(1, Ordering::Relaxed);
                self.requested.notify_one();
                self.allow.notified().await;
                Access::Allow
            }
        }

        let key = SecretKey::generate();
        let admission = Arc::new(Admission {
            issuer: key.public(), attempts: AtomicUsize::new(0), requested: Notify::new(), allow: Notify::new(),
        });
        let mut relay = RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
        relay.access = admission.clone();
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        let server = Server::spawn(config).await?;
        let url: RelayUrl = format!("http://{}", server.http_addr().unwrap()).parse()?;
        let ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(key).clear_ip_transports().relay_mode(RelayMode::custom([url.clone()]))
            .bind().await?;
        ep.try_home_relays().await;
        timeout(Duration::from_secs(4), admission.requested.notified()).await?;
        assert!(crate::ticket_addresses(&ep).get().is_empty());
        ep.try_home_relays().await;
        admission.allow.notify_one();
        let issued = timeout(Duration::from_secs(3), crate::ticket(&ep, false)).await??;
        assert_eq!(issued.endpoint_addr().relay_urls().collect::<Vec<_>>(), [&url]);
        assert_eq!(issued.endpoint_addr().ip_addrs().count(), 0);
        assert_eq!(admission.attempts.load(Ordering::Relaxed), 1);
        ep.close().await;
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn disconnected_home_moves_to_the_surviving_relay() -> Result<()> {
        use iroh::endpoint::presets;
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use std::net::Ipv4Addr;

        async fn local() -> Result<(Server, RelayUrl)> {
            let mut config = ServerConfig::default();
            config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
            let server = Server::spawn(config).await?;
            let url = format!("http://{}", server.http_addr().unwrap()).parse()?;
            Ok((server, url))
        }

        let (first, a) = local().await?;
        let (second, b) = local().await?;
        let candidates = RelayMap::from_iter([a.clone(), b.clone()]);
        let times = latencies(&candidates, DnsResolver::new(), &Default::default()).await;
        assert_eq!(
            times.len(),
            2,
            "both real relay connections must answer pings"
        );
        let ranked = RelayPool {
            routes: Default::default(),
            candidates,
            selected: Some(a.clone()),
        };
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(ranked.mode())
            .bind()
            .await?;
        ranked.monitor(ep.clone());
        timeout(Duration::from_secs(8), ep.online()).await?;
        assert!(ep.addr().relay_urls().any(|u| u == &a));
        first.shutdown().await?;
        timeout(Duration::from_secs(40), async {
            let mut changes = ep.watch_addr();
            while !changes.get().relay_urls().any(|u| u == &b) {
                changes.updated().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ep.close().await;
        second.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn deferred_ranking_selects_reachable_relay_in_background() -> Result<()> {
        use iroh::endpoint::presets;
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use std::net::Ipv4Addr;

        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await?;
        let live: RelayUrl = format!("http://{}", server.http_addr().unwrap()).parse()?;
        let dead: RelayUrl = "http://127.0.0.1:1".parse()?;
        let native = paxri_config::Native {
            relay_urls: Some(vec![dead.clone().into(), live.clone().into()]),
            ..Default::default()
        };
        let pool = RelayPool::configured(&native, false, Default::default()).unwrap();
        assert!(!pool.uses_public_relay());
        let active = pool.mode().relay_map();
        assert_eq!(active.urls::<Vec<_>>().len(), 2);
        active.remove(&dead);
        assert!(pool.candidates.contains(&dead), "standby nodes must remain eligible for the next probe");
        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(pool.mode())
            .bind()
            .await?;
        let mut nodes = pool.monitor(ep.clone()).subscribe();
        timeout(Duration::from_secs(12), async {
            let mut changes = ep.watch_addr();
            loop {
                let urls: Vec<_> = changes.get().relay_urls().cloned().collect();
                if urls == vec![live.clone()] {
                    break;
                }
                changes.updated().await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        timeout(
            Duration::from_secs(12),
            nodes.wait_for(|rows| {
                rows.len() == 2
                    && rows
                        .iter()
                        .any(|r| r.url == *live && r.connected && r.rtt_ms.is_some())
                    && rows.iter().any(|r| {
                        r.url == *dead
                            && !r.connected
                            && r.checked_at_ms.is_some()
                            && r.rtt_ms.is_none()
                    })
            }),
        )
        .await??;
        ep.close().await;
        server.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn directory_relay_can_become_home_and_is_withdrawn_after_expiry() -> Result<()> {
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use paxri_config::nodes::DirectoryStatus;

        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((std::net::Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await?;
        let live: RelayUrl = format!("http://{}", server.http_addr().unwrap()).parse()?;
        let dead: RelayUrl = "http://127.0.0.1:1".parse()?;
        let pool = RelayPool {
            routes: Default::default(),
            candidates: RelayMap::from_iter([dead.clone()]),
            selected: None,
        };
        let observers = pool.discovery().qad_servers.unwrap();
        let ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(pool.mode()).bind().await?;
        let (directory, state) = watch::channel(DirectoryStatus::default());
        let mut nodes = pool.monitor_directory(ep.clone(), Some(state)).subscribe();
        directory.send_modify(|d| d.relays.push(live.clone().into()));
        timeout(Duration::from_secs(12), nodes.wait_for(|rows| {
            rows.iter().any(|r| r.url == *live && r.connected && r.rtt_ms.is_some())
        })).await.context("discovered relay did not become the connected home")??;
        assert!(ep.addr().relay_urls().any(|url| url == &live));
        assert!(observers.contains(&live));
        directory.send_modify(|d| d.relays.clear());
        timeout(Duration::from_secs(12), nodes.wait_for(|rows| {
            rows.len() == 1 && rows[0].url == *dead
        })).await.context("withdrawn relay remained in candidate rows")??;
        assert!(!observers.contains(&live));
        timeout(Duration::from_secs(12), async {
            let mut addr = ep.watch_addr();
            while addr.get().relay_urls().any(|url| url == &live) {
                addr.updated().await?;
            }
            Ok::<_, anyhow::Error>(())
        }).await.context("withdrawn relay remained in the advertised endpoint address")??;
        ep.close().await;
        server.shutdown().await?;
        Ok(())
    }
}
