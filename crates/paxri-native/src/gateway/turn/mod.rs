//! An admitted primary connection negotiates one private pair of TURN allocations.
mod allocation;
mod credentials;
mod probes;
mod transport;

use crate::journal::ConnectionLog;
use paxri_core::network_log::Level;
use anyhow::{Context, Result, ensure};
use credentials::Credentials;
use futures_util::{FutureExt, StreamExt};
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, PathProbe, RecvStream, SendStream},
};
use paxri_config::DeviceCapabilities;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, watch},
    time::{Instant, sleep, timeout},
};
use transport::Candidate;
pub(super) use transport::{ID, Network, address};

pub(super) const TAG: u8 = 0xf1;
const RETRY: Duration = Duration::from_secs(60);
const SETUP: Duration = Duration::from_secs(25);
const PATH_PROBE_DELAYS: [Duration; 3] = [
    Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10),
];
const BACKUP_PROBE_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) struct Session {
    journal: ConnectionLog,
    policy: super::paths::Policy,
    pub(super) measurements_changed: tokio::sync::Notify,
    network: Network,
    endpoint: Endpoint,
    conn: Connection,
    remote: watch::Sender<Option<DeviceCapabilities>>,
    incoming: Semaphore,
    last_offer: Mutex<Option<Instant>>,
}

impl Session {
    pub(super) fn carrier(&self, addr: &iroh_base::CustomAddr) -> Option<paxri_config::Url> {
        self.network.carrier(self.conn.remote_id(), addr)
    }

    pub(super) fn new(network: Network, endpoint: Endpoint, conn: Connection, policy: super::paths::Policy, journal: ConnectionLog) -> Arc<Self> {
        let this = Arc::new(Self {
            network,
            journal,
            policy,
            measurements_changed: Default::default(),
            endpoint,
            conn,
            remote: watch::channel(None).0,
            incoming: Semaphore::new(1),
            last_offer: Default::default(),
        });
        {
            let session = this.clone();
            tokio::spawn(async move {
                tokio::select! { _ = session.conn.closed() => {}, _ = session.manage() => {} }
            });
        }
        this
    }

    pub(super) fn capabilities(&self, caps: DeviceCapabilities) {
        self.remote.send_if_modified(|previous| {
            if *previous == Some(caps) {
                return false;
            }
            *previous = Some(caps);
            true
        });
    }

    fn initiates(&self, peer: DeviceCapabilities) -> bool {
        // A legacy issuing peer always initiates. Both current gateways fetch their own login.
        !peer.turn_issuer && peer.turn_local && self.endpoint.id() < self.conn.remote_id()
    }

    async fn manage(&self) {
        let mut remote = self.remote.subscribe();
        if remote.wait_for(|v| v.is_some()).await.is_err() {
            return;
        }
        // Give normal direct-path validation a chance before acquiring paid allocations.
        sleep(Duration::from_secs(3)).await;
        let mut paths = std::pin::pin!(self.conn.paths_stream());
        let mut directory = self.network.servers.directory.clone();
        let mut measurements = self.policy.subscribe();
        loop {
            let caps = *remote.borrow_and_update();
            let current = self.conn.paths();
            let selected = current.iter().find(|p| p.is_selected());
            let worthwhile = selected.is_some_and(|p| {
                let direct = super::paths::kind(p.remote_addr()) == paxri_core::connection::PathKind::Direct;
                self.network.servers.can_allocate(|url| !direct || self.policy.turn_estimate(self.conn.stable_id(), url)
                    .is_some_and(|sum| super::paths::beats_direct(sum, p.rtt())))
            });
            if worthwhile && caps.is_some_and(|c| c.turn_paths && self.initiates(c)) {
                let mut retry_at = Instant::now() + RETRY;
                let attempt = async {
                    let (mut tx, mut rx) = self.conn.open_bi().await?;
                    tx.set_priority(1)?;
                    tx.write_u8(TAG).await?;
                    write(&mut tx, &Credentials::default()).await?;
                    let setup = self.prepare(&mut tx, &mut rx).await?;
                    Ok::<_, anyhow::Error>((setup, tx, rx))
                };
                match timeout(SETUP, attempt).await {
                    Ok(Ok((prepared, tx, rx))) => {
                        // The responder starts its offer limit after it receives
                        // the request. Its candidate proves that clock has started.
                        retry_at = Instant::now() + RETRY;
                        if let Err(err) = self.serve(prepared, tx, rx).await {
                            self.journal.turn(Level::Warn, format!(
                                "TURN route ended for {}: {err:#}",
                                self.conn.remote_id().fmt_short()
                            ));
                        }
                    }
                    Ok(Err(err)) => self.journal.turn(Level::Warn, format!(
                        "TURN setup failed for {}: {err:#}",
                        self.conn.remote_id().fmt_short()
                    )),
                    Err(_) => self.journal.turn(Level::Warn, format!(
                        "TURN setup timed out for {}",
                        self.conn.remote_id().fmt_short()
                    )),
                }
                tokio::time::sleep_until(retry_at).await;
            } else {
                tokio::select! {
                    _ = self.measurements_changed.notified() => {},
                    changed = measurements.changed() => if changed.is_err() { return; },
                    changed = remote.changed() => if changed.is_err() { return; },
                    update = paths.next() => if update.is_none() { return; },
                    changed = async { match &mut directory {
                        Some(rx) => rx.changed().await,
                        None => std::future::pending().await,
                    } } => if changed.is_err() { directory = None; },
                }
            }
        }
    }

    pub(super) async fn accept(&self, mut tx: SendStream, mut rx: RecvStream) -> Result<()> {
        let _permit = self
            .incoming
            .try_acquire()
            .context("TURN offer already active")?;
        tx.set_priority(1)?;
        let mut remote = self.remote.subscribe();
        let caps = timeout(Duration::from_secs(3), remote.wait_for(|v| v.is_some()))
            .await??
            .context("missing peer capabilities")?;
        ensure!(
            caps.turn_paths && (caps.turn_issuer || caps.turn_local) && !self.initiates(caps),
            "unexpected TURN offer"
        );
        {
            let mut last = self.last_offer.lock().expect("TURN offer time");
            ensure!(last.is_none_or(|t| t.elapsed() >= RETRY), "TURN rate limit");
            *last = Some(Instant::now());
        }
        let prepared = timeout(SETUP, async {
            let _: Credentials = read(&mut rx).await?;
            self.prepare(&mut tx, &mut rx).await
        })
        .await??;
        self.serve(prepared, tx, rx).await
    }

    async fn prepare(&self, tx: &mut SendStream, rx: &mut RecvStream) -> Result<Prepared> {
        let allocation = self.network.servers.allocate(|url| self.policy.turn_estimate(self.conn.stable_id(), url)).await?;
        let local = Candidate::new(allocation.socket.local_addr()?)?;
        let carrier = super::paths::fingerprint(allocation.endpoint.url().as_str());
        let host = super::paths::fingerprint(&allocation.endpoint.host);
        let share = self.remote.borrow().is_some_and(|c| c.relay_rtts);
        write(tx, &Offer { candidate: local, node: share.then(|| (host.clone(), carrier.clone())) }).await?;
        let offer: Offer = read(rx).await?;
        let peer = offer.candidate;
        let valid = peer.valid();
        #[cfg(test)]
        let valid = valid || self.network.servers.fixture && peer.address.ip().is_loopback();
        ensure!(
            valid && peer.custom() != local.custom(),
            "invalid peer TURN candidate"
        );
        transport::validate(&allocation, peer).await.with_context(|| format!(
            "TURN allocation challenge via {} to {}", allocation.endpoint.url(), peer.address))?;
        let peer_carrier = offer.node.and_then(|(other_host, key)| {
            // A single TURN service can allocate on different IPs. The validated
            // QUIC RTT includes forwarding between those allocations.
            (share && host == other_host && key.len() == 32)
                .then(|| other_host + &key)
        });
        let route = self.network.register(self.conn.remote_id(), peer, allocation.endpoint.url(), (host + &carrier, peer_carrier))?;
        Ok(Prepared {
            route,
            allocation,
            peer,
        })
    }

    // A TURN allocation can still exchange datagrams after QUIC retires its path.
    // Only the QUIC client can open it, so both gateways watch their own admission.
    async fn maintain_path(&self, target: &TransportAddr) -> Result<()> {
        let mut changes = std::pin::pin!(self.conn.path_events());
        let mut measurements = self.policy.subscribe();
        let mut attempts = 0;
        let mut retry_at = Instant::now();
        let mut compare_at = Instant::now() + BACKUP_PROBE_INTERVAL;
        let mut opening = std::future::pending::<String>().boxed();
        let mut last_result = String::from("no validation result yet");
        let mut request = String::new();
        loop {
            let paths = self.conn.paths();
            let direct = paths.iter().find(|p| p.is_selected()
                && super::paths::kind(p.remote_addr()) == paxri_core::connection::PathKind::Direct);
            let candidate = paths.iter().find(|p| p.remote_addr() == target);
            let worthwhile = direct.as_ref().is_none_or(|p| self.policy.turn_path_sum(self.conn.stable_id(), target)
                .is_some_and(|sum| super::paths::beats_direct(sum, p.rtt())));
            let missing = worthwhile && candidate.is_none();
            let backup = direct.is_none() && candidate.as_ref().is_some_and(|p| !p.is_selected());
            if !missing {
                if attempts != 0 && candidate.is_some() {
                    last_result = "previous path validated".into();
                }
                attempts = 0;
                retry_at = Instant::now();
            }
            if !backup {
                compare_at = Instant::now() + BACKUP_PROBE_INTERVAL;
            }
            tokio::select! {
                outcome = &mut opening => {
                    last_result = outcome;
                    opening = std::future::pending().boxed();
                    continue;
                }
                _ = self.measurements_changed.notified() => continue,
                changed = measurements.changed() => {
                    if changed.is_err() { return Ok(()); }
                    continue;
                }
                changed = changes.next() => {
                    let Some(event) = changed else { return Ok(()) };
                    if let iroh::endpoint::PathEvent::Closed { id, remote_addr, reason: Some(reason), last_stats, .. } = event
                        && &remote_addr == target
                    {
                        self.journal.turn(Level::Warn, format!("TURN path {id} closed for {} on connection {}: {reason:?}, RTT {:?}, lost {}/{} packets",
                            self.conn.remote_id().fmt_short(), self.conn.stable_id(), last_stats.rtt,
                            last_stats.lost_packets, last_stats.sent_packets));
                    }
                    continue;
                }
                _ = tokio::time::sleep_until(retry_at), if missing => {
                    let Some(delay) = PATH_PROBE_DELAYS.get(attempts) else {
                        anyhow::bail!("QUIC TURN validation failed after {attempts} probes: role={:?}, open_paths={}, last_request={request}, result={last_result}",
                            self.conn.side(), paths.len());
                    };
                    self.journal.turn(Level::Debug, format!("requested TURN path validation for {} (attempt {})",
                        self.conn.remote_id().fmt_short(), attempts + 1));
                    attempts += 1;
                    retry_at = Instant::now() + *delay;
                }
                _ = tokio::time::sleep_until(compare_at), if backup => {
                    compare_at = Instant::now() + BACKUP_PROBE_INTERVAL;
                }
            }
            match self.endpoint.probe_connection_path_detailed(&self.conn, target.clone()).await {
                PathProbe::Retired => anyhow::bail!("TURN session retired: {:?}", self.conn.close_reason()),
                PathProbe::WaitingForPeer => request = "awaiting path open by remote QUIC client".into(),
                PathProbe::Failed(reason) => {
                    request = "probe rejected".into();
                    last_result = reason;
                }
                PathProbe::Accepted => request = "ping sent on open path".into(),
                PathProbe::Opening(future) => {
                    let id = future.path_id();
                    request = format!("opening QUIC path {id:?}");
                    opening = async move {
                        match future.await {
                            Ok(_) => format!("QUIC path {id:?} validated"),
                            Err(e) => format!("QUIC path {id:?}: {e}"),
                        }
                    }.boxed();
                }
            }
        }
    }

    async fn serve(
        &self,
        mut prepared: Prepared,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) -> Result<()> {
        let target = TransportAddr::Custom(prepared.peer.custom());
        let mut interface = prepared.allocation.interface.clone();
        let remaining = prepared.allocation.remaining();
        let control = async {
            timeout(SETUP, async {
                tx.write_u8(1).await?;
                ensure!(rx.read_u8().await? == 1, "invalid TURN ready message");
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            self.journal.turn(Level::Debug, format!(
                "TURN allocation ready for peer {} on connection {}: {:?}, {} via local {:?}, server {}, remote allocation {}",
                self.conn.remote_id().fmt_short(), self.conn.stable_id(), self.conn.side(),
                prepared.allocation.endpoint.url(), prepared.allocation.client.local,
                prepared.allocation.client.server, prepared.peer.address
            ));
            // Keep the allocation tied to this exact primary admission and to the peer's lease.
            let reason = tokio::select! {
                result = self.maintain_path(&target) => { result?; "connection closed" }
                _ = self.conn.closed() => "connection closed",
                remote = rx.read_u8() => match remote {
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => "peer released its allocation",
                    Err(e) => return Err(e).context("reading peer TURN control stream"),
                    Ok(_) => "peer released its allocation",
                },
                _ = sleep(remaining.saturating_sub((remaining / 10).min(Duration::from_secs(120)))) => "credential renewal",
                _ = interface.changed() => "outbound interface changed",
            };
            self.journal.turn(Level::Debug, format!("retiring TURN allocation for {}: {reason}", self.conn.remote_id().fmt_short()));
            tx.finish()?;
            Ok(())
        };
        let result = tokio::select! {
            result = control => result,
            result = prepared.route.forward(&prepared.allocation, prepared.peer) => result,
        };
        drop(prepared);
        self.endpoint
            .withdraw_remote_path(self.conn.remote_id(), target)
            .await;
        result
    }
}

#[derive(Deserialize, Serialize)]
struct Offer {
    #[serde(flatten)]
    candidate: Candidate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    node: Option<(String, String)>,
}

struct Prepared {
    route: transport::Route,
    allocation: allocation::Allocation,
    peer: Candidate,
}

async fn write<T: Serialize>(tx: &mut SendStream, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= 4096, "oversized TURN control message");
    tx.write_u16(bytes.len() as u16).await?;
    tx.write_all(&bytes).await?;
    Ok(())
}

async fn read<T: DeserializeOwned>(rx: &mut RecvStream) -> Result<T> {
    let len = rx.read_u16().await? as usize;
    ensure!(
        (1..=4096).contains(&len),
        "invalid TURN control message size"
    );
    let mut buf = vec![0; len];
    rx.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(|_| anyhow::anyhow!("invalid TURN control message"))
}

#[cfg(test)]
mod tests;
