//! Auxiliary stream admission and active-link lifetime.
use super::{
    BULK_LOG_TARGET, Bulk, IDLE, LINK_LABEL, SecondaryLease,
    feedback::PeerLoad,
    load::Load,
    monitor::{DirectionalPressure, evaluate_auxiliary_window},
    protocol::LoadReport,
    routes::{AuxCarrier, PathIdentity, carrier_converged},
    state::Phase,
};
use crate::gateway::telemetry::{ConnectionTelemetry, MONITOR_INTERVAL, Sampler, StreamMeter};
use crate::{
    CONNECT_TIMEOUT,
    gateway::connections::{
        NativeSession, NativeStream, is_low_latency_priority, status_stream_kind, stream_priority,
    },
};
use anyhow::Result;
use iroh::{
    TransportAddr,
    endpoint::{Connection, RecvStream, SendStream},
};
use paxri_core::{
    StreamKind,
    connection::{PeerConnection, unix_time_ms},
    network_log::{EventKind, Level},
    session::{FileDirection, IncomingStream},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
    task::JoinSet,
    time::{Instant, timeout},
};

#[derive(Debug)]
pub(super) struct Link {
    pub(super) conn: Connection,
    pub(super) address: TransportAddr,
    pub(super) identity: PathIdentity,
    pub(super) since: i64,
    pub(super) usage: Mutex<Usage>,
    pub(super) telemetry: Arc<ConnectionTelemetry>,
    pub(super) _carrier: AuxCarrier,
    pub(super) _secondary_lease: SecondaryLease,
}

#[derive(Debug)]
pub(super) struct Usage {
    pub(super) streams: BTreeMap<StreamKind, usize>,
    pub(super) idle_since: Instant,
    pub(super) draining: bool,
    pub(super) load: Load,
    pub(super) peer: PeerLoad,
}

impl Usage {
    pub(super) fn total(&self) -> usize {
        self.streams.values().sum()
    }
}

pub(in crate::gateway::connections) struct Lease {
    link: Arc<Link>,
    kind: StreamKind,
}

impl Lease {
    pub(in crate::gateway::connections) fn register_stream(
        &self,
        priority: i32,
    ) -> Arc<StreamMeter> {
        self.link.telemetry.traffic.register(priority)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut usage = self.link.usage.lock().expect("bulk stream count");
        if let Some(n) = usage.streams.get_mut(&self.kind) {
            *n -= 1;
            if *n == 0 {
                usage.streams.remove(&self.kind);
            }
        }
        if usage.total() == 0 {
            usage.idle_since = Instant::now();
        }
    }
}

impl Link {
    pub(super) fn accepts(kind: StreamKind) -> bool {
        !is_low_latency_priority(stream_priority(kind))
    }

    fn reserve(
        self: &Arc<Self>,
        kind: StreamKind,
        admit: impl FnOnce(&mut Usage) -> bool,
    ) -> Option<Lease> {
        let mut usage = self.usage.lock().expect("bulk stream count");
        if usage.draining || self.conn.close_reason().is_some() || !admit(&mut usage) {
            return None;
        }
        let category = status_stream_kind(kind);
        *usage.streams.entry(category).or_default() += 1;
        Some(Lease {
            link: self.clone(),
            kind: category,
        })
    }

    /// The peer already made its outgoing scheduling decision.
    pub(super) fn lease(self: &Arc<Self>, kind: StreamKind) -> Option<Lease> {
        self.reserve(kind, |_| true)
    }

    pub(super) fn lease_when_ready(
        self: &Arc<Self>,
        kind: StreamKind,
        direction: Option<FileDirection>,
    ) -> Option<Lease> {
        self.reserve(kind, |usage| {
            let now = Instant::now();
            let active = usage.total();
            usage.peer.admits(now, direction, active) && usage.load.admit(now, direction, active)
        })
    }

    fn spawn_feedback(
        self: &Arc<Self>,
        mut tx: SendStream,
        mut rx: RecvStream,
        mut reports: watch::Receiver<LoadReport>,
        tasks: &mut JoinSet<()>,
    ) {
        let link = self.clone();
        tasks.spawn(async move {
            let send = async {
                loop {
                    let report = *reports.borrow_and_update();
                    // Coalesce application-side updates while the preceding write waits.
                    if !matches!(timeout(Duration::from_secs(2), tx.write_u8(report.encode())).await,
                        Ok(Ok(())))
                    {
                        return Err::<(), anyhow::Error>(anyhow::anyhow!("load report write failed"));
                    }
                    if reports.changed().await.is_err() {
                        return Ok(());
                    }
                }
            };
            let receive = async {
                loop {
                    // A successful QUIC write can still be buffered. Stop this report
                    // channel after a receive gap so old queued flags cannot revive it.
                    let report = match timeout(Duration::from_secs(2), rx.read_u8()).await {
                        Ok(Ok(bits)) => LoadReport::decode(bits),
                        Ok(Err(err)) => Err(err.into()),
                        Err(err) => Err(err.into()),
                    };
                    match report {
                        Ok(report) => link.usage.lock().expect("bulk stream count")
                            .peer.observe(Instant::now(), report),
                        Err(err) => return Err::<(), anyhow::Error>(err),
                    }
                }
            };
            // Dropping the other future stops both directions on EOF, timeout or error.
            let result = tokio::select! {
                result = send => result,
                result = receive => result,
            };
            if let Err(err) = result {
                log::debug!(target: BULK_LOG_TARGET, "auxiliary load report ended: {err}; draining");
            }
            link.drain();
        });
    }

    fn drain(&self) {
        self.usage.lock().expect("bulk stream count").draining = true;
    }

    pub(super) fn retire_if_idle(&self, primary_converged: bool) -> bool {
        let mut usage = self.usage.lock().expect("bulk stream count");
        // Stop admitting on convergence, but preserve existing leases until completion.
        // There is no score expiry: observations come from current business traffic.
        usage.draining |=
            primary_converged || (usage.total() == 0 && usage.idle_since.elapsed() >= IDLE);
        usage.draining && usage.total() == 0
    }
}

impl Bulk {
    pub(super) fn live(&self) -> Option<Arc<Link>> {
        if !self.has_live_link.load(Ordering::Acquire) {
            return None;
        }
        let mut state = self.state.lock().expect("bulk path");
        match &state.phase {
            Phase::Active(link) if link.conn.close_reason().is_none() => Some(link.clone()),
            Phase::Active(_) => {
                state.phase = Phase::Idle;
                state.retired_at = Some(Instant::now());
                self.has_live_link.store(false, Ordering::Release);
                None
            }
            _ => {
                self.has_live_link.store(false, Ordering::Release);
                None
            }
        }
    }

    pub(in crate::gateway::connections) fn status(
        &self,
        primary: &NativeSession,
    ) -> Option<PeerConnection> {
        let link = self.live()?;
        let streams = link
            .usage
            .lock()
            .expect("bulk stream count")
            .streams
            .clone();
        Some(primary.physical_status(&link.conn, &link.telemetry, link.since, LINK_LABEL, streams))
    }
}

impl NativeSession {
    /// Open only on an already-validated link, using fresh passive load feedback.
    /// High-priority streams stay on primary; no caller waits for auxiliary setup.
    pub(in crate::gateway::connections) async fn try_open_auxiliary(
        &self,
        kind: StreamKind,
        priority: i32,
        direction: Option<FileDirection>,
    ) -> Option<NativeStream> {
        if !Link::accepts(kind) {
            return None;
        }
        let link = self.bulk.live()?;
        // The sender has stronger congestion evidence than the receiver. Fresh
        // peer reports supplement local observations in the opposite direction.
        let (primary_tx, primary_rx) = link
            .usage
            .lock()
            .expect("bulk stream count")
            .peer
            .primary_pressure(
                Instant::now(),
                self.bulk.tx_pressured(),
                self.bulk.rx_pressured(),
            );
        let primary_pressured = match direction {
            Some(FileDirection::Upload) => primary_tx,
            Some(FileDirection::Download) => primary_rx,
            None => primary_tx || primary_rx,
        };
        if !primary_pressured {
            return None;
        }
        let (aux_addr, _) = self.bulk.selected(&link.conn)?;
        let (_, primary_id) = self.bulk.selected(&self.conn)?;
        if aux_addr != link.address
            || carrier_converged(&primary_id, &link.identity, link._carrier.bound_local_if())
        {
            link.drain();
            return None;
        }
        let lease = link.lease_when_ready(kind, direction)?;
        match timeout(Duration::from_secs(2), async {
            let mut stream = self
                .open_on_with_priority(&link.conn, kind, Some(lease), priority)
                .await?;
            anyhow::ensure!(
                stream.read_u8().await? == 1,
                "auxiliary path closed before dispatch"
            );
            Ok::<_, anyhow::Error>(stream)
        })
        .await
        {
            Ok(Ok(stream)) => Some(stream),
            _ => {
                // A failed admission must not add the same two-second delay to every
                // subsequent stream. Existing streams keep their leases while draining.
                link.drain();
                None
            }
        }
    }

    pub(super) fn install_bulk(
        &self,
        expected_attempt: Option<u64>,
        conn: Connection,
        address: TransportAddr,
        identity: PathIdentity,
        carrier: AuxCarrier,
        secondary_lease: SecondaryLease,
        control: Option<(SendStream, RecvStream)>,
    ) -> Result<()> {
        let link = Arc::new(Link {
            conn,
            address,
            identity,
            since: unix_time_ms(),
            usage: Mutex::new(Usage {
                streams: BTreeMap::new(),
                idle_since: Instant::now(),
                draining: false,
                load: Load::default(),
                peer: PeerLoad::new(control.is_some()),
            }),
            telemetry: Arc::default(),
            _carrier: carrier,
            _secondary_lease: secondary_lease,
        });
        {
            let mut state = self.bulk.state.lock().expect("bulk path");
            let phase_ok = match (&state.phase, expected_attempt) {
                (
                    Phase::PreparingOutgoing { attempt_id, .. }
                    | Phase::AcceptingInbound { attempt_id, .. },
                    Some(id),
                ) => *attempt_id == id,
                (Phase::Idle, None) => true,
                (Phase::Active(old), None) => old.conn.close_reason().is_some(),
                _ => false,
            };
            anyhow::ensure!(
                self.conn.close_reason().is_none() && phase_ok,
                "auxiliary path already retired or occupied"
            );
            state.phase = Phase::Active(link.clone());
            state.cooldown_until = None;
            state.cooldown_kind = None;
            state.consecutive_failures = 0;
            state.cooldown_topology.clear();
            state.inbound_cooldown_until = None;
            state.inbound_cooldown_kind = None;
            state.inbound_cooldown_topology.clear();
            state.retired_at = None;
            self.bulk.has_live_link.store(true, Ordering::Release);
        }
        self.bulk.log_event(
            &self.journal,
            EventKind::Route,
            Level::Info,
            format!(
                "Auxiliary installed: {} ({}), scheduling from passive load",
                link.address,
                link._carrier.describe()
            ),
        );
        let log = self.journal.for_link(&link.conn, link.since);
        self.observe_routes(link.conn.clone(), link.telemetry.clone(), log, LINK_LABEL);
        let session = self.clone();
        tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            let (reports, report_rx) = watch::channel(LoadReport {
                primary_tx: session.bulk.tx_pressured(),
                primary_rx: session.bulk.rx_pressured(),
                auxiliary_tx: false,
                auxiliary_rx: false,
            });
            if let Some((tx, rx)) = control {
                link.spawn_feedback(tx, rx, report_rx, &mut tasks);
            }
            let mut tick = tokio::time::interval(MONITOR_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut sampler = Sampler::new(&link.telemetry, &link.conn);
            let mut directional = DirectionalPressure::default();
            let reason = loop {
                tokio::select! {
                    _ = session.conn.closed() => break "primary closed",
                    _ = session.bulk.incoming.closed() => break "gateway stopped",
                    _ = tick.tick() => {
                        let window = sampler.sample(&link.telemetry, &link.conn);
                        let mut auxiliary_pressure = (true, true);
                        if let Some((prev, cur)) = window.paths {
                            let baseline = directional.rx_baseline_for(cur.path_id);
                            let assessment =
                                evaluate_auxiliary_window(&prev, &cur, window.streams, window.elapsed, baseline);
                            let (tx, rx) = directional.update(&cur, assessment);
                            // Zero traffic is a valid idle-load observation.
                            link.usage.lock().expect("bulk stream count")
                                .load.observe(window.at, tx, rx);
                            auxiliary_pressure = (tx, rx);
                        } else {
                            directional.reset();
                        }
                        // Heartbeats contain only local passive observations. Never feed
                        // peer-derived pressure back to the peer, which could latch forever.
                        reports.send_replace(LoadReport {
                            primary_tx: session.bulk.tx_pressured(),
                            primary_rx: session.bulk.rx_pressured(),
                            auxiliary_tx: auxiliary_pressure.0,
                            auxiliary_rx: auxiliary_pressure.1,
                        });
                        let converged = session.bulk.selected(&session.conn).is_some_and(|(_, p)| {
                            carrier_converged(&p, &link.identity, link._carrier.bound_local_if())
                        });
                        if link.retire_if_idle(converged) {
                            break if converged { "paths converged" } else { "idle or draining" };
                        }
                    }
                    _ = tasks.join_next(), if !tasks.is_empty() => {},
                    stream = link.conn.accept_bi() => {
                        let Ok((mut tx, mut rx)) = stream else { break "auxiliary connection closed" };
                        let Ok(permit) = session.bulk.headers.clone().try_acquire_owned() else { continue };
                        let link = link.clone();
                        let session = session.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            let Ok(Ok(kind)) = timeout(CONNECT_TIMEOUT, StreamKind::read(&mut rx)).await else { return };
                            if !Link::accepts(kind) {
                                return;
                            }
                            let Some(lease) = link.lease(kind) else { return };
                            if tx.write_u8(1).await.is_err() { return; }
                            let stream = session.stream(
                                kind, rx, tx, Some(lease), stream_priority(kind),
                            );
                            let _ = session.bulk.incoming.send(IncomingStream {
                                session: session.clone(),
                                kind,
                                stream,
                            }).await;
                        });
                    }
                }
            };
            link.conn.close(0u32.into(), b"auxiliary path retired");
            {
                let mut state = session.bulk.state.lock().expect("bulk path");
                if matches!(&state.phase, Phase::Active(current) if Arc::ptr_eq(current, &link)) {
                    state.phase = Phase::Idle;
                    state.retired_at = Some(Instant::now());
                    session.bulk.has_live_link.store(false, Ordering::Release);
                }
            }
            session.bulk.log_event(
                &session.journal,
                EventKind::Connection,
                Level::Info,
                format!("Auxiliary retired: {reason}"),
            );
        });
        Ok(())
    }
}
