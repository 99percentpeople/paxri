//! Local TURN carrier RTTs. A Binding request uses the selected socket without creating an allocation.
use super::{Network, allocation::Servers, credentials::Credentials};
use anyhow::Result;
use crate::gateway::egress::Routes;
use iroh_relay::client::InterfaceWatch;
use futures_util::{StreamExt, stream};
use iroh::{Endpoint, Watcher};
use paxri_config::nodes::TurnEndpoint;
use paxri_core::connection::{TurnProbe, TurnProbes, unix_time_ms};
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};

const RECHECK: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

impl Network {
    pub(in crate::gateway) fn monitor_probes(
        &self,
        endpoint: Endpoint,
    ) -> watch::Sender<TurnProbes> {
        let servers = self.servers.clone();
        let probes = servers.probes.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = endpoint.closed() => {},
                _ = servers.monitor(&endpoint) => {},
            }
        });
        probes
    }
}

impl Servers {
    async fn monitor(&self, endpoint: &Endpoint) {
        let mut directory = self.directory.clone().filter(|_| self.urls.is_none());
        let mut interfaces = self.routes.changes();
        let mut networks = endpoint.watch_network_interfaces();
        networks.get();
        let mut reset = true;
        loop {
            let selected = self.selected_urls();
            let endpoints: Vec<_> = selected
                .iter()
                .filter_map(|url| TurnEndpoint::parse(url).ok())
                .collect();
            self.probes.send_if_modified(|old| {
                let next = endpoints
                    .iter()
                    .map(|ep| {
                        let url = ep.url();
                        let sample = if reset {
                            TurnProbe::default()
                        } else {
                            old.get(&url).copied().unwrap_or_default()
                        };
                        (url, sample)
                    })
                    .collect();
                if *old == next {
                    return false;
                }
                *old = next;
                true
            });
            let round = async {
                let mut probes = stream::iter(endpoints)
                    .map(|ep| async move {
                        let rtt_ms = self.routes.measure(&ep.url(), |route| {
                            let sample = self.measure_on(&ep, route);
                            async move { timeout(PROBE_TIMEOUT, sample).await.ok()?.ok() }
                        }).await.map(|rtt| rtt.as_millis() as u64);
                        (
                            ep.url(),
                            TurnProbe {
                                checked_at_ms: Some(unix_time_ms()),
                                routes: self.routes.rtts(&ep.url()),
                                rtt_ms,
                            },
                        )
                    })
                    .buffer_unordered(4);
                let mut reachable = false;
                while let Some((url, probe)) = probes.next().await {
                    reachable |= probe.rtt_ms.is_some();
                    self.probes.send_modify(|rows| {
                        rows.insert(url, probe);
                    });
                }
                sleep(if reachable || selected.is_empty() {
                    RECHECK
                } else {
                    Duration::from_secs(60)
                })
                .await;
            };
            // Cancel in-flight probes when their interface or candidate list is superseded.
            reset = tokio::select! {
                _ = round => false,
                _ = Routes::changed(&mut interfaces) => true,
                update = networks.updated() => { if update.is_err() { return; } true },
                updated = async {
                    match &mut directory {
                        Some(d) => d.wait_for(|d| d.turn != selected).await.is_ok(),
                        None => std::future::pending().await,
                    }
                } => { if !updated { return; } false },
            };
        }
    }

    #[cfg(test)]
    pub(super) async fn measure(&self, ep: &TurnEndpoint) -> Result<Duration> {
        self.measure_on(ep, self.routes.selected(&ep.url())).await
    }

    async fn measure_on(&self, ep: &TurnEndpoint, route: InterfaceWatch) -> Result<Duration> {
        let client = self.open_client(ep, Credentials::default(), route).await?;
        let mut samples = [Duration::ZERO; 3];
        for sample in &mut samples {
            let start = Instant::now();
            client.client.send_binding_request().await?;
            *sample = start.elapsed();
        }
        samples.sort_unstable();
        Ok(samples[1])
    }
}

/// Rank new attempts only. Keep configured order near the best measurement and keep every fallback.
pub(super) fn rank(endpoints: &mut [TurnEndpoint], probes: &TurnProbes, now: i64) {
    let fresh = |ep: &TurnEndpoint| {
        let sample = probes.get(&ep.url())?;
        let age = now.checked_sub(sample.checked_at_ms?)?;
        (0..=2 * RECHECK.as_millis() as i64)
            .contains(&age)
            .then_some(sample.rtt_ms)
            .flatten()
    };
    let Some(best) = endpoints.iter().filter_map(fresh).min() else {
        return;
    };
    endpoints.sort_by_cached_key(|ep| match fresh(ep) {
        Some(ms) if ms <= best.saturating_add(5) => (false, 0),
        Some(ms) => (false, ms),
        None => (true, 0),
    });
}
