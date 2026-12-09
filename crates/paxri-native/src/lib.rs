//! Native iroh transport and standalone authenticated connectivity probes.
pub mod gateway;
pub mod directory;
pub use paxri_identity as identity;
mod relay;
mod journal;

use std::{sync::Arc, time::{Duration, Instant}};

use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, TransportAddr, Watcher,
    endpoint::{Bbr3Config, Connection, QuicTransportConfig, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
pub use iroh::SecretKey;
pub use iroh_tickets::endpoint::EndpointTicket;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{sleep, timeout},
};
use paxri_config::Native;

const ALPN: &[u8] = b"paxri/probe/1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
// Allow a stalled direct path to expire and QUIC to recover over the relay.
const IO_TIMEOUT: Duration = Duration::from_secs(35);

pub async fn bind(key: SecretKey, config: &Native, no_relay: bool) -> Result<Endpoint> {
    bind_probe(key, config, no_relay, false).await
}

pub async fn bind_probe(
    key: SecretKey,
    config: &Native,
    no_relay: bool,
    relay_only: bool,
) -> Result<Endpoint> {
    bind_probe_with_directory(key, config, no_relay, relay_only, None).await
}

pub async fn bind_probe_with_directory(
    key: SecretKey, config: &Native, no_relay: bool, relay_only: bool,
    directory: Option<tokio::sync::watch::Receiver<paxri_config::nodes::DirectoryStatus>>,
) -> Result<Endpoint> {
    let routes = gateway::egress::Routes::configured(config.allow_proxy_bypass).await;
    let mut relays = relay::RelayPool::configured(config, no_relay, routes.clone());
    ensure!(!relay_only || relays.is_some(), "A relay-only probe requires an enabled relay");
    if let Some(pool) = &mut relays {
        pool.rank().await;
    }
    let mut builder = builder(key, config, Discovery::Disabled, relays.as_ref());
    if relay_only {
        builder = builder.clear_ip_transports();
    }
    if routes.enabled() { builder = builder.portmapper_config(iroh::endpoint::PortmapperConfig::Disabled); }
    let endpoint = builder.bind().await?;
    routes.topology().start(endpoint.clone(), routes.clone(), None, config.allow_proxy_bypass).await;
    if routes.enabled() { gateway::LanMapping::start(endpoint.clone(), config.upnp, routes, None).until_endpoint_closes(); }
    if let Some(pool) = relays {
        pool.monitor_directory(endpoint.clone(), directory.filter(|_| config.configured_relays().is_none()));
    }
    Ok(endpoint)
}

/// Network callbacks supplied by the Android host.
#[cfg(target_os = "android")]
pub mod android_network {
    pub use crate::gateway::egress::android::{
        mark_secondary_unavailable, set_lookup, set_secondary_interface_demand, system_changed,
        update,
    };
    pub use iroh_relay::client::set_android_proxy_selector;
}

#[test]
fn offline_relay_list_matches_iroh() {
    let official: Vec<paxri_config::Url> = RelayMode::Default.relay_map()
        .urls::<Vec<_>>().into_iter().map(Into::into).collect();
    assert_eq!(paxri_config::nodes::default_relay_urls(), official);
}

fn mapping_protocols(upnp: bool) -> portmapper::Config {
    portmapper::Config { enable_upnp: upnp, ..Default::default() }
}

#[derive(Clone, Copy)]
enum Discovery {
    Disabled,
    PublishAndResolve,
}

fn builder(
    key: SecretKey,
    config: &Native,
    discovery: Discovery,
    relays: Option<&relay::RelayPool>,
) -> iroh::endpoint::Builder {
    let public = config.relay_url.is_none() && relays.is_some_and(relay::RelayPool::uses_public_relay);
    let preset = match discovery {
        Discovery::PublishAndResolve if public => Endpoint::builder(presets::N0),
        _ => Endpoint::builder(presets::Minimal),
    };
    let builder = preset.relay_mode(relays.map_or(RelayMode::Disabled, relay::RelayPool::mode));
    let builder = match relays {
        Some(relays) => builder.net_report_config(relays.discovery()).relay_interface(relays.routes.relay_watch()),
        None => builder,
    };
    let transport = QuicTransportConfig::builder()
        .congestion_controller_factory(Arc::new(Bbr3Config::default()))
        .build();
    builder
        .transport_config(transport)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Custom(mapping_protocols(config.upnp)))
        .ca_tls_config(iroh::tls::CaTlsConfig::system())
        .secret_key(key)
}

#[derive(Debug)]
struct Responder {
    allowed_peer: EndpointId,
}

impl ProtocolHandler for Responder {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        if conn.remote_id() != self.allowed_peer {
            conn.close(1u32.into(), b"peer not allowed");
            return Ok(());
        }
        serve_stream(&conn)
            .await
            .map_err(|e| AcceptError::from_boxed(e.into()))
    }
}

async fn serve_stream(conn: &Connection) -> Result<()> {
    let (mut tx, mut rx) = timeout(IO_TIMEOUT, conn.accept_bi()).await??;
    let count = timeout(IO_TIMEOUT, rx.read_u16()).await??;
    ensure!((1..=300).contains(&count), "invalid probe count");
    for seq in 1..=count {
        timeout(IO_TIMEOUT, async {
            ensure!(rx.read_u16().await? == seq, "unexpected probe sequence");
            tx.write_u16(seq).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("probe idle timeout")??;
    }
    tx.finish()?;
    // Keep the connection alive until the client has consumed the final echo.
    timeout(IO_TIMEOUT, conn.closed())
        .await
        .context("client close timeout")?;
    Ok(())
}

pub fn listen(endpoint: Endpoint, allowed_peer: EndpointId) -> Router {
    Router::builder(endpoint)
        .accept(ALPN, Responder { allowed_peer })
        .spawn()
}

async fn prefer_home_relay(endpoint: &Endpoint, no_relay: bool) {
    if !no_relay {
        // A LAN or already reachable IP can work even when the relay is unavailable.
        let _ = timeout(Duration::from_secs(8), endpoint.online()).await;
    }
}

fn ticket_addresses(endpoint: &Endpoint) -> impl Watcher<Value = EndpointAddr> + use<> {
    endpoint.watch_addr().or(endpoint.home_relay_status()).map(|(mut addr, status)| {
        // iroh exposes the chosen home URL as soon as dialing starts.
        addr.addrs.retain(|candidate| match candidate {
            TransportAddr::Relay(url) => status.iter().any(|r| r.url() == url && r.is_connected()),
            _ => true,
        });
        addr
    })
}

pub async fn ticket(endpoint: &Endpoint, no_relay: bool) -> Result<EndpointTicket> {
    let ready = async {
        prefer_home_relay(endpoint, no_relay).await;
        let mut candidates = ticket_addresses(endpoint).map(|addr| (!addr.is_empty()).then_some(addr));
        candidates.initialized().await
    };
    tokio::select! {
        biased;
        _ = endpoint.closed() => anyhow::bail!("Endpoint closed while waiting for address candidates"),
        result = timeout(CONNECT_TIMEOUT, ready) => {
            let addr = result.map_err(|_| anyhow::anyhow!(
                "No address candidates after {}s. Check the network interface{}.",
                CONNECT_TIMEOUT.as_secs(), if no_relay { "" } else { " or relay connection" },
            ))?;
            Ok(EndpointTicket::new(addr))
        }
    }
}

/// Bootstrap a paired connection through the peer's known home relay.
pub fn relay_ticket(peer: EndpointId, config: &Native) -> Result<EndpointTicket> {
    let relays = config.configured_relays().filter(|r| !r.is_empty()).context(
        "pass --ticket or configure shared network.relay_urls on both peers",
    )?;
    let addr = relays.iter().fold(EndpointAddr::new(peer), |addr, url| {
        addr.with_relay_url(url.clone().into())
    });
    Ok(EndpointTicket::new(addr))
}

pub struct Sample {
    pub sequence: u16,
    pub elapsed: Duration,
    pub path: &'static str,
    pub address: String,
    pub path_tx_bytes: u64,
    pub path_rx_bytes: u64,
}

pub async fn probe(
    endpoint: &Endpoint,
    dest: EndpointTicket,
    expected: EndpointId,
    count: u16,
    mut report: impl FnMut(Sample),
) -> Result<()> {
    ensure!((1..=300).contains(&count), "probe count must be in 1..=300");
    let addr = dest.endpoint_addr();
    ensure!(addr.id == expected, "ticket does not match configured peer");
    let conn = timeout(CONNECT_TIMEOUT, endpoint.connect(addr.clone(), ALPN))
        .await
        .context("connecting to peer timed out")??;
    let (mut tx, mut rx) = timeout(IO_TIMEOUT, conn.open_bi()).await??;
    timeout(IO_TIMEOUT, tx.write_u16(count)).await??;
    for sequence in 1..=count {
        let start = Instant::now();
        timeout(IO_TIMEOUT, async {
            tx.write_u16(sequence).await?;
            ensure!(rx.read_u16().await? == sequence, "incorrect probe reply");
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("probe reply timeout")??;
        let elapsed = start.elapsed();
        let paths = conn.paths();
        let mut sample = Sample {
            sequence,
            elapsed,
            path: "unknown",
            address: String::new(),
            path_tx_bytes: 0,
            path_rx_bytes: 0,
        };
        if let Some(path) = paths.iter().find(|p| p.is_selected()) {
            sample.path = if path.is_ip() {
                "direct"
            } else if path.is_relay() {
                "relay"
            } else {
                "other"
            };
            sample.address = path.remote_addr().to_string();
            let stats = path.stats();
            sample.path_tx_bytes = stats.udp_tx.bytes;
            sample.path_rx_bytes = stats.udp_rx.bytes;
        }
        report(sample);
        if sequence < count {
            sleep(Duration::from_secs(1)).await;
        }
    }
    tx.finish()?;
    timeout(IO_TIMEOUT, rx.read_to_end(0))
        .await
        .context("waiting for final FIN")??;
    conn.close(0u32.into(), b"probe complete");
    Ok(())
}
