//! An admitted primary connection negotiates one private pair of TURN allocations.
mod allocation;
mod credentials;
mod probes;
mod transport;

use crate::journal::ConnectionLog;
use anyhow::{Context, Result, ensure};
use credentials::Credentials;
use futures_util::{FutureExt, StreamExt};
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, PathProbe, RecvStream, SendStream},
};
use paxri_config::DeviceCapabilities;
use paxri_core::network_log::Level;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Semaphore, watch},
    time::{Instant, sleep, timeout},
};
pub(in crate::gateway) use transport::Candidate;
pub(super) use transport::{ID, Network, address, local_ip_recoverable};

pub(super) const TAG: u8 = 0xf1;
const RETRY: Duration = Duration::from_secs(60);
const SETUP: Duration = Duration::from_secs(25);
const PATH_PROBE_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

#[derive(Debug)]
pub(super) struct Session {
    journal: ConnectionLog,
    policy: super::paths::Policy,
    telemetry: Arc<super::telemetry::ConnectionTelemetry>,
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

    pub(super) fn new(
        network: Network,
        endpoint: Endpoint,
        conn: Connection,
        policy: super::paths::Policy,
        journal: ConnectionLog,
        telemetry: Arc<super::telemetry::ConnectionTelemetry>,
    ) -> Arc<Self> {
        let this = Arc::new(Self {
            network,
            journal,
            policy,
            telemetry,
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
            let id = self.conn.stable_id();
            let observations = self.telemetry.paths(&self.conn, super::telemetry::SNAPSHOT_MAX_AGE);
            let open = self.policy.relay_candidates(&observations);
            let worthwhile = self
                .network
                .servers
                .can_allocate(|url| open.wants_turn(|| self.policy.turn_estimate(id, url)));
            if worthwhile && caps.is_some_and(|c| c.turn_paths && self.initiates(c)) {
                let mut retry_at = Instant::now() + RETRY;
                let attempt = async {
                    let (mut tx, mut rx) = self.conn.open_bi().await?;
                    tx.set_priority(2)?;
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
                            self.journal.turn(
                                Level::Warn,
                                format!(
                                    "TURN route ended for {}: {err:#}",
                                    self.conn.remote_id().fmt_short()
                                ),
                            );
                        }
                    }
                    Ok(Err(err)) => self.journal.turn(
                        Level::Warn,
                        format!(
                            "TURN setup failed for {}: {err:#}",
                            self.conn.remote_id().fmt_short()
                        ),
                    ),
                    Err(_) => self.journal.turn(
                        Level::Warn,
                        format!(
                            "TURN setup timed out for {}",
                            self.conn.remote_id().fmt_short()
                        ),
                    ),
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
        tx.set_priority(2)?;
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
        let allocation = self
            .network
            .servers
            .allocate(|url| self.policy.turn_estimate(self.conn.stable_id(), url))
            .await?;
        let local = Candidate::new(allocation.socket.local_addr()?)?;
        write(tx, &local).await?;
        let peer: Candidate = read(rx).await?;
        let valid = peer.valid();
        #[cfg(test)]
        let valid = valid || self.network.servers.fixture && peer.address.ip().is_loopback();
        ensure!(
            valid && peer.custom() != local.custom(),
            "invalid peer TURN candidate"
        );
        transport::validate(&allocation, peer)
            .await
            .with_context(|| {
                format!(
                    "TURN allocation challenge via {} to {}",
                    allocation.endpoint.url(),
                    peer.address
                )
            })?;
        let local_ip = allocation.client.local.map(|addr| addr.ip());
        let local_if = local_ip.and_then(|ip| self.network.servers.routes.interface_for_ip(ip));
        let route = self.network.register(
            self.conn.remote_id(),
            peer,
            allocation.endpoint.url(),
            local_ip,
            local_if,
        )?;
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
        let mut attempts = 0;
        let mut retry_at = Instant::now();
        let mut opening = std::future::pending::<String>().boxed();
        let mut last_result = String::from("no validation result yet");
        let mut request = String::new();
        loop {
            let paths = self.conn.paths();
            let candidate = paths.iter().find(|p| p.remote_addr() == target);
            // Both peers have committed their allocations. The QUIC client must
            // validate the path even when only the other peer wanted the backup.
            let missing = candidate.is_none();
            if !missing {
                if attempts != 0 {
                    last_result = "previous path validated".into();
                }
                attempts = 0;
                retry_at = Instant::now();
            }
            tokio::select! {
                outcome = &mut opening => {
                    last_result = outcome;
                    opening = std::future::pending().boxed();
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
            }
            match self
                .endpoint
                .probe_connection_path_detailed(&self.conn, target.clone())
                .await
            {
                PathProbe::Retired => {
                    anyhow::bail!("TURN session retired: {:?}", self.conn.close_reason())
                }
                PathProbe::WaitingForPeer => {
                    request = "awaiting path open by remote QUIC client".into()
                }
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
                    }
                    .boxed();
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
            self.journal.turn(
                Level::Debug,
                format!(
                    "retiring TURN allocation for {}: {reason}",
                    self.conn.remote_id().fmt_short()
                ),
            );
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

struct Prepared {
    route: transport::Route,
    allocation: allocation::Allocation,
    peer: Candidate,
}

/// An allocated TURN socket awaiting peer candidate exchange for an auxiliary connection.
pub(in crate::gateway) struct PendingAuxTurn {
    allocation: allocation::Allocation,
    local: Candidate,
    local_if: Option<u64>,
    bound_local_if: Option<u64>,
}

impl PendingAuxTurn {
    pub(in crate::gateway) fn candidate(&self) -> Candidate {
        self.local
    }
}

/// Live interface-bound TURN carrier owned by an auxiliary link. Dropping stops forwarding,
/// releases the allocation, and withdraws the private custom path.
#[derive(Debug)]
pub(in crate::gateway) struct AuxTurn {
    pub(in crate::gateway) addr: iroh_base::CustomAddr,
    pub(in crate::gateway) carrier: paxri_config::Url,
    /// Actual local route, including an inferred system interface.
    pub(in crate::gateway) local_if: Option<u64>,
    /// Explicit secondary binding; absent on a peer using its ordinary system route.
    pub(in crate::gateway) bound_local_if: Option<u64>,
    task: tokio::task::JoinHandle<()>,
    endpoint: Endpoint,
    peer: iroh::EndpointId,
}

impl Drop for AuxTurn {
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

impl Network {
    /// Allocate a TURN socket bound to an optional physical interface (or default bypass/system
    /// route when `interface_override` is `None`) for an auxiliary data connection.
    pub(in crate::gateway) async fn allocate_auxiliary(
        &self,
        paired_rtt: impl FnMut(&paxri_config::Url) -> Option<Duration>,
        interface_override: Option<iroh_relay::client::InterfaceWatch>,
        bound_local_if: Option<u64>,
    ) -> Result<PendingAuxTurn> {
        ensure!(
            interface_override.is_some() == bound_local_if.is_some(),
            "auxiliary TURN interface binding and identity must be supplied together"
        );
        let allocation = self
            .servers
            .allocate_with_interface(paired_rtt, interface_override)
            .await?;
        let local = Candidate::new(allocation.socket.local_addr()?)?;
        let local_if = bound_local_if.or_else(|| {
            allocation
                .client
                .local
                .and_then(|addr| self.servers.routes.interface_for_ip(addr.ip()))
        });
        Ok(PendingAuxTurn {
            allocation,
            local,
            local_if,
            bound_local_if,
        })
    }

    /// Validate peer TURN reachability, register the private custom path, and run forwarding
    /// bound to the lifetime of `aux_conn` and the returned [`AuxTurn`] guard.
    pub(in crate::gateway) async fn activate_auxiliary(
        &self,
        pending: PendingAuxTurn,
        peer_candidate: Candidate,
        endpoint: Endpoint,
        aux_conn: Connection,
    ) -> Result<AuxTurn> {
        let valid = peer_candidate.valid();
        #[cfg(test)]
        let valid = valid || (self.servers.fixture && peer_candidate.address.ip().is_loopback());
        ensure!(
            valid && peer_candidate.custom() != pending.local.custom(),
            "invalid peer auxiliary TURN candidate"
        );
        let mut interface = pending.allocation.interface.clone();
        tokio::select! {
            biased;
            _ = interface.changed() => {
                anyhow::bail!("auxiliary TURN interface changed before activation");
            }
            result = transport::validate(&pending.allocation, peer_candidate) => result,
        }
        .with_context(|| {
            format!(
                "auxiliary TURN challenge via {} to {}",
                pending.allocation.endpoint.url(),
                peer_candidate.address
            )
        })?;
        let peer_id = aux_conn.remote_id();
        let carrier = pending.allocation.endpoint.url();
        let local_ip = pending.allocation.client.local.map(|addr| addr.ip());
        let local_if = pending.local_if;
        let bound_local_if = pending.bound_local_if;
        let mut route =
            self.register(peer_id, peer_candidate, carrier.clone(), local_ip, local_if)?;
        let addr = peer_candidate.custom();
        let target = TransportAddr::Custom(addr.clone());
        let allocation = pending.allocation;
        let remaining = allocation.remaining();
        let withdraw_ep = endpoint.clone();
        let task = tokio::spawn(async move {
            let reason = tokio::select! {
                res = route.forward(&allocation, peer_candidate) => {
                    if let Err(err) = res {
                        log::debug!(target: "paxri_native::gateway::turn", "auxiliary TURN forward ended: {err:#}");
                    }
                    "forward ended"
                }
                _ = aux_conn.closed() => "auxiliary connection closed",
                _ = sleep(remaining.saturating_sub((remaining / 10).min(Duration::from_secs(120)))) => "credential expiry",
                _ = interface.changed() => "outbound interface changed",
            };
            drop(route);
            drop(allocation);
            if aux_conn.close_reason().is_none() && reason != "auxiliary connection closed" {
                aux_conn.close(0u32.into(), b"auxiliary TURN carrier ended");
            }
            withdraw_ep.withdraw_remote_path(peer_id, target).await;
        });
        Ok(AuxTurn {
            addr,
            carrier,
            local_if,
            bound_local_if,
            task,
            endpoint,
            peer: peer_id,
        })
    }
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
