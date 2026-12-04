//! An admitted primary connection negotiates one private pair of TURN allocations.
mod allocation;
mod credentials;
mod probes;
mod transport;

use anyhow::{Context, Result, ensure};
use credentials::Credentials;
use futures_util::StreamExt;
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, RecvStream, SendStream},
};
use paxri_config::DeviceCapabilities;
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
    network: Network,
    endpoint: Endpoint,
    conn: Connection,
    remote: watch::Sender<Option<DeviceCapabilities>>,
    incoming: Semaphore,
    last_offer: Mutex<Option<Instant>>,
}

impl Session {
    pub(super) fn new(network: Network, endpoint: Endpoint, conn: Connection) -> Arc<Self> {
        let this = Arc::new(Self {
            network,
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
        loop {
            let caps = *remote.borrow_and_update();
            let uses_relay = self
                .conn
                .paths()
                .iter()
                .any(|p| p.is_selected() && !p.is_ip()
                    && !matches!(p.remote_addr(), TransportAddr::Custom(a) if a.id() == super::direct::ID));
            if uses_relay
                && caps.is_some_and(|c| c.turn_paths && self.initiates(c))
                && self.network.servers.can_allocate()
            {
                let started = Instant::now();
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
                        if let Err(err) = self.serve(prepared, tx, rx).await {
                            log::debug!(
                                "TURN route ended for {}: {err}",
                                self.conn.remote_id().fmt_short()
                            );
                        }
                    }
                    Ok(Err(err)) => log::debug!(
                        "TURN setup failed for {}: {err}",
                        self.conn.remote_id().fmt_short()
                    ),
                    Err(_) => log::debug!(
                        "TURN setup timed out for {}",
                        self.conn.remote_id().fmt_short()
                    ),
                }
                tokio::time::sleep_until(started + RETRY).await;
            } else {
                tokio::select! {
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
        let allocation = self.network.servers.allocate().await?;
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
        transport::validate(&allocation, peer).await?;
        let route = self.network.register(self.conn.remote_id(), peer)?;
        Ok(Prepared {
            route,
            allocation,
            peer,
        })
    }

    // A TURN allocation can still exchange datagrams after QUIC retires its path.
    // Only the QUIC client can open it, so both gateways watch their own admission.
    async fn maintain_path(&self, target: &TransportAddr) -> Result<()> {
        let mut changes = std::pin::pin!(self.conn.paths_stream());
        let mut attempts = 0;
        let mut retry_at = Instant::now();
        let mut compare_at = Instant::now() + BACKUP_PROBE_INTERVAL;
        loop {
            let paths = self.conn.paths();
            let direct = !self.network.servers.routes.enabled() && paths.iter().any(|p| p.is_selected() && p.is_ip());
            let candidate = paths.iter().find(|p| p.remote_addr() == target);
            let missing = !direct && candidate.is_none();
            let backup = !direct && candidate.is_some_and(|p| !p.is_selected());
            if !missing {
                attempts = 0;
                retry_at = Instant::now();
            }
            if !backup {
                compare_at = Instant::now() + BACKUP_PROBE_INTERVAL;
            }
            tokio::select! {
                changed = changes.next() => {
                    if changed.is_none() { return Ok(()); }
                    continue;
                }
                _ = tokio::time::sleep_until(retry_at), if missing => {
                    let delay = PATH_PROBE_DELAYS.get(attempts)
                        .context("QUIC did not validate the TURN path; replacing allocation")?;
                    log::debug!("requested TURN path validation for {} (attempt {})",
                        self.conn.remote_id().fmt_short(), attempts + 1);
                    attempts += 1;
                    retry_at = Instant::now() + *delay;
                }
                _ = tokio::time::sleep_until(compare_at), if backup => {
                    compare_at = Instant::now() + BACKUP_PROBE_INTERVAL;
                }
            }
            ensure!(self.endpoint.probe_connection_path(&self.conn, target.clone()).await,
                "retired TURN session");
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
            log::debug!(
                "TURN allocation ready for peer {}",
                self.conn.remote_id().fmt_short()
            );
            // Keep the allocation tied to this exact primary admission and to the peer's lease.
            let reason = tokio::select! {
                result = self.maintain_path(&target) => { result?; "connection closed" }
                _ = self.conn.closed() => "connection closed",
                _ = rx.read_u8() => "peer released its allocation",
                _ = sleep(remaining.saturating_sub((remaining / 10).min(Duration::from_secs(120)))) => "credential renewal",
                _ = interface.changed() => "outbound interface changed",
            };
            log::debug!("retiring TURN allocation for {}: {reason}", self.conn.remote_id().fmt_short());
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
