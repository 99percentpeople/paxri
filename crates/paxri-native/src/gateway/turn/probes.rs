//! Local TURN carrier RTTs. A Binding request uses the selected socket without creating an allocation.
use paxri_core::tuning::relay::{PROBE_INTERVAL, RTT_VALIDITY_MS};
use super::{Network, allocation::Servers, credentials::Credentials};
use anyhow::Result;
use iroh_relay::client::InterfaceWatch;
use futures_util::{StreamExt, stream};
use iroh::Endpoint;
use paxri_config::nodes::TurnEndpoint;
use paxri_core::connection::{TurnProbe, TurnProbes, unix_time_ms};
use std::{collections::BTreeMap, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until, timeout},
};

const CONFIRM: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

// Publish the first usable RTT immediately, then confirm it after startup contention subsides.
// Also confirm a large regression once. A second similar reading resumes the normal cadence.
fn next_probe(previous: Option<u64>, current: Option<u64>) -> Duration {
    match (previous, current) {
        (_, None) => RETRY,
        (None, Some(_)) => CONFIRM,
        (Some(old), Some(new)) if new.saturating_sub(old) >= old.max(50) => CONFIRM,
        _ => PROBE_INTERVAL,
    }
}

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
                _ = servers.monitor() => {},
            }
        });
        probes
    }
}

impl Servers {
    async fn monitor(&self) {
        let mut directory = self.directory.clone().filter(|_| self.urls.is_none());
        let mut topology = self.routes.topology().subscribe();
        let mut reset = true;
        let mut deadlines = BTreeMap::new();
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
            deadlines.retain(|url, _| !reset && self.probes.borrow().contains_key(url));
            let round = async {
                let now = Instant::now();
                let due = endpoints.into_iter().filter(|ep| {
                    deadlines.get(&ep.url()).is_none_or(|at| *at <= now)
                }).collect::<Vec<_>>();
                let mut probes = stream::iter(due)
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
                while let Some((url, probe)) = probes.next().await {
                    let previous = self.probes.borrow().get(&url).and_then(|p| p.rtt_ms);
                    deadlines.insert(url.clone(), Instant::now() + next_probe(previous, probe.rtt_ms));
                    self.probes.send_modify(|rows| {
                        rows.insert(url, probe);
                    });
                }
                if let Some(at) = deadlines.values().min() {
                    sleep_until(*at).await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            // Cancel in-flight probes when their interface or candidate list is superseded.
            reset = tokio::select! {
                _ = round => false,
                update = topology.major_changed() => { if update.is_err() { return; } true },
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
        Ok(samples[0])
    }
}

/// Rank new attempts only. Keep configured order near the best measurement and keep every fallback.
pub(super) fn rank(endpoints: &mut [TurnEndpoint], probes: &TurnProbes, now: i64) {
    let fresh = |ep: &TurnEndpoint| {
        let sample = probes.get(&ep.url())?;
        let age = now.checked_sub(sample.checked_at_ms?)?;
        (0..=RTT_VALIDITY_MS)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cold_or_regressed_carrier_confirms_once_and_a_failed_carrier_retries() {
        assert_eq!(next_probe(None, Some(857)), CONFIRM);
        assert_eq!(next_probe(Some(857), Some(41)), PROBE_INTERVAL);
        assert_eq!(next_probe(Some(41), Some(857)), CONFIRM);
        assert_eq!(next_probe(Some(857), Some(850)), PROBE_INTERVAL);
        assert_eq!(next_probe(Some(4), Some(9)), PROBE_INTERVAL);
        assert_eq!(next_probe(Some(41), None), RETRY);
        assert_eq!(next_probe(None, None), RETRY);
    }
}
