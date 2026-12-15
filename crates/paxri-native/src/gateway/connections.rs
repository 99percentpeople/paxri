//! One logical session per identity with an optional load-driven auxiliary data path. The smaller endpoint
//! key serializes admission when both peers dial. Application streams open after selection.
mod bulk;
use crate::journal::{ConnectionLog, Journal};
use super::telemetry::{ConnectionTelemetry, SNAPSHOT_MAX_AGE, StreamMeter};
use paxri_core::{network_log::{EventKind, Level}, session::priority};

pub(super) use bulk::PROTOCOL as BULK_PROTOCOL;

use crate::{CONNECT_TIMEOUT, EndpointTicket};
use anyhow::{Context, Result};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, TransportAddr,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use paxri_config::{Config, DeviceInfo};
use paxri_core::{
    PeerSession, StreamKind,
    connection::{
        ConnectionEvent, ConnectionPath, ConnectionPhase, ConnectionTraffic, EgressRoute, PathKind, PeerConnection, unix_time_ms,
    },
    session::{IncomingStream, PROTOCOL, StreamRequest},
};
use std::{
    collections::BTreeMap,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, Join, ReadBuf},
    sync::{Mutex as AsyncMutex, Semaphore, mpsc, watch},
    task::JoinSet,
    time::timeout,
};

#[derive(Clone, Debug)]
pub struct NativeSession {
    journal: ConnectionLog,
    conn: Connection,
    token: [u8; 16],
    bulk: Arc<bulk::Bulk>,
    turn: Option<Arc<super::turn::Session>>,
    direct: Option<super::direct::DirectUdp>,
    aux_relay: Option<super::aux_relay::AuxRelay>,
    connected_at_ms: i64,
    activity: Arc<Mutex<BTreeMap<StreamKind, usize>>>,
    probe: Arc<Mutex<Option<watch::Receiver<Option<bool>>>>>,
}

impl super::NativeTransport {
    /// All observers share the in-flight health check, even if a caller stops waiting.
    pub fn start_connection_probe(self: &Arc<Self>, session: &NativeSession) -> watch::Receiver<Option<bool>> {
        let mut active = session.probe.lock().expect("connection probe");
        if let Some(probe) = &*active {
            return probe.clone();
        }
        let (done, result) = watch::channel(None);
        *active = Some(result.clone());
        let transport = self.clone();
        let session = session.clone();
        tokio::spawn(async move {
            let alive = paxri_core::probe_connection(&session).await;
            let peer = session.conn.remote_id();
            if !alive && transport.connections.retire(peer, &session) {
                let message = format!("Retiring unresponsive connection to {peer}");
                session.journal.write(EventKind::Connection, Level::Warn, message);
                transport.refresh_presence();
            }
            let mut active = session.probe.lock().expect("connection probe");
            done.send_replace(Some(alive));
            *active = None;
        });
        result
    }
}

/// The usage counter lives as long as the stream, including through a TCP half-close.
pub struct NativeStream {
    io: Join<RecvStream, SendStream>,
    session: NativeSession,
    kind: StreamKind,
    bulk: Option<bulk::Lease>,
    meter: Option<Arc<StreamMeter>>,
}
impl NativeStream {
    /// Wait for all transmitted bytes and the FIN before retiring a one-shot endpoint.
    pub async fn wait_for_delivery(&self) -> Result<()> {
        let stopped = timeout(CONNECT_TIMEOUT, self.io.writer().stopped())
            .await.context("Timed out waiting for the peer to acknowledge the TCP stream")??;
        anyhow::ensure!(stopped.is_none(), "The peer stopped reading the TCP stream");
        Ok(())
    }
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        if let Some(meter) = &self.meter {
            let tracker = match &self.bulk {
                Some(lease) => lease.traffic(),
                None => &self.session.bulk.telemetry.traffic,
            };
            tracker.close(meter);
        }
        if self.bulk.is_some() { return; }
        let mut streams = self.session.activity.lock().expect("session activity");
        if let Some(n) = streams.get_mut(&self.kind) {
            *n -= 1;
            if *n == 0 {
                streams.remove(&self.kind);
            }
        }
    }
}
impl AsyncRead for NativeStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.io).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll
            && let Some(meter) = &self.meter
        {
            meter.record_rx(buf.filled().len().saturating_sub(before));
        }
        poll
    }
}
impl AsyncWrite for NativeStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let poll = Pin::new(&mut self.io).poll_write(cx, buf);
        if let Some(meter) = &self.meter {
            meter.set_write_pending(poll.is_pending());
        }
        if let Poll::Ready(Ok(n)) = &poll
            && let Some(meter) = &self.meter
        {
            meter.record_tx(*n);
        }
        poll
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        let poll = Pin::new(&mut self.io).poll_shutdown(cx);
        if poll.is_ready()
            && let Some(meter) = &self.meter
        {
            meter.set_write_pending(false);
        }
        poll
    }
}

impl paxri_core::session::StreamPriority for NativeStream {
    fn set_priority(&self, priority: i32) {
        let _ = self.io.writer().set_priority(priority);
        if let Some(meter) = &self.meter {
            meter.set_priority(priority);
            if !is_low_latency_priority(priority) && self.bulk.is_none() {
                self.session.bulk.wake_monitor();
            }
        }
    }
}

/// Higher-priority streams stay on the low-latency primary path; normal and bulk data
/// streams (`<= 0`) are eligible for transparent auxiliary routing.
pub(super) fn is_low_latency_priority(priority: i32) -> bool {
    priority > priority::NORMAL
}

pub(super) fn stream_priority(kind: StreamKind) -> i32 {
    match kind {
        StreamKind::ManagedTerminal
        | StreamKind::Terminal
        | StreamKind::Command
        | StreamKind::ForwardRules
        | StreamKind::Listen => priority::INTERACTIVE,
        StreamKind::Services
        | StreamKind::ForwardedTcp
        | StreamKind::ForwardedUdp
        | StreamKind::Pipe => priority::NORMAL,
        StreamKind::Files => priority::BULK,
    }
}

/// Use established activity categories so older status clients can read the report.
pub(super) fn status_stream_kind(kind: StreamKind) -> StreamKind {
    match kind {
        StreamKind::Pipe => StreamKind::Command,
        StreamKind::ManagedTerminal => StreamKind::Terminal,
        StreamKind::ForwardedUdp => StreamKind::Services,
        other => other,
    }
}

fn incoming_stream_priority(kind: StreamKind) -> i32 {
    match kind {
        // Start incoming Services streams at probe priority so DeviceInfo replies
        // jump ahead of bulk forwarding; serve_services demotes TCP/UDP forwards to 0.
        StreamKind::Services => priority::CONTROL,
        other => stream_priority(other),
    }
}

impl NativeSession {
    fn observe_routes(&self, conn: Connection, telemetry: Arc<ConnectionTelemetry>, journal: ConnectionLog, label: &'static str) {
        journal.write(EventKind::Connection, Level::Info, format!("{label} opened"));
        let session = self.clone();
        let selected = |conn: &Connection| conn.paths().iter().find(|p| p.is_selected())
            .map(|p| (p.id(), p.remote_addr().clone(), p.local_addr().clone()));
        let mut events = conn.path_events();
        let mut snapshot = selected(&conn);
        tokio::spawn(async move {
            use futures_util::StreamExt;
            use iroh::endpoint::PathEvent;
            let mut previous = None;
            loop {
                let (path_id, remote, local) = if let Some(path) = snapshot.take() {
                    path
                } else {
                    // Drain queued selections before the close notification, including paths
                    // that have already disappeared from the current metrics snapshot.
                    tokio::select! {
                        biased;
                        event = events.next() => match event {
                            Some(PathEvent::Selected { id, remote_addr, local_addr, .. }) => (id, remote_addr, local_addr),
                            Some(PathEvent::Lagged { missed, .. }) => {
                                journal.write(EventKind::Connection, Level::Warn,
                                    format!("Missed at least {missed} path events; resuming from the current route"));
                                previous = None;
                                events = conn.path_events();
                                snapshot = selected(&conn);
                                continue;
                            }
                            Some(_) => continue,
                            None => break,
                        },
                        _ = conn.closed() => break,
                    }
                };
                if previous.as_ref().is_some_and(|(id, _)| *id == path_id) { continue; }
                let rtt = telemetry.path_rtt(&conn, path_id).map(|rtt| rtt.as_millis() as u64);
                let row = session.describe_address(&remote, &local, true, rtt.unwrap_or_default());
                let route = match row.kind {
                    PathKind::Turn => row.turn_url.as_ref()
                        .and_then(|u| paxri_config::nodes::TurnEndpoint::parse(u).ok())
                        .map_or_else(|| "TURN (local server unavailable)".into(), |server| {
                            format!("TURN {}:{} {}", server.host, server.port, server.transport.label())
                        }),
                    PathKind::Relay => {
                        let url = row.address.parse::<paxri_config::Url>().ok();
                        let host = url.as_ref().and_then(|u| u.host_str()).unwrap_or(&row.address);
                        match url.as_ref().and_then(|u| u.port()) {
                            Some(port) => format!("iroh Relay {host}:{port}"),
                            None => format!("iroh Relay {host}"),
                        }
                    }
                    PathKind::Direct => format!("Direct UDP {}", row.address),
                    kind => format!("{} {}", kind.label(), row.address),
                };
                let change = match &previous {
                    Some((_, last)) if last == &route => format!("Selected a new path to {route}"),
                    Some((_, last)) => format!("Switched from {last} to {route}"),
                    None => format!("Initial route: {route}"),
                };
                previous = Some((path_id, route));
                let measured = rtt.map(|ms| format!(" (peer RTT {ms} ms)")).unwrap_or_default();
                journal.write(EventKind::Route, Level::Info, format!("{change}{measured}"));
            }
            journal.write(EventKind::Connection, Level::Info, format!("Connection closed: {}",
                conn.close_reason().map_or_else(|| "path observer ended".into(), |e| e.to_string())));
        });
    }

    pub fn id(&self) -> usize {
        self.conn.stable_id()
    }

    pub fn same_connection(&self, other: &Self) -> bool {
        self.token == other.token && self.conn.remote_id() == other.conn.remote_id()
    }

    pub async fn closed(&self) {
        self.conn.closed().await;
    }

    #[cfg(test)]
    pub(super) fn quic_connection(&self) -> &Connection {
        &self.conn
    }

    /// Retire this specific connection after a failed application-level round trip.
    pub fn close_unresponsive(&self) {
        self.conn.close(0u32.into(), b"peer is not responding");
    }
    pub(super) fn add_paths(&self, address: &mut EndpointAddr) {
        address.addrs.extend(
            self.conn
                .paths()
                .iter()
                .filter(|path| !matches!(path.remote_addr(), TransportAddr::Custom(a) if matches!(a.id(), super::turn::ID | super::direct::ID | super::aux_relay::ID)))
                .map(|path| path.remote_addr().clone()),
        );
    }

    fn stream(
        &self, kind: StreamKind, rx: RecvStream, tx: SendStream, bulk: Option<bulk::Lease>,
        priority: i32,
    ) -> NativeStream {
        let _ = tx.set_priority(priority);
        let kind = status_stream_kind(kind);
        let meter = if bulk.is_none() {
            *self.activity.lock().expect("session activity").entry(kind).or_default() += 1;
            self.bulk
                .is_enabled()
                .then(|| self.bulk.register_primary_stream(priority))
        } else {
            bulk.as_ref().map(|lease| lease.traffic().register(priority))
        };
        NativeStream {
            io: tokio::io::join(rx, tx),
            session: self.clone(),
            kind,
            bulk,
            meter,
        }
    }
    pub fn status(&self) -> PeerConnection {
        self.physical_status(&self.conn, &self.bulk.telemetry, self.connected_at_ms, "Shared connection",
            self.activity.lock().expect("session activity").clone())
    }

    pub fn connection_statuses(&self) -> Vec<PeerConnection> {
        std::iter::once(self.status()).chain(self.bulk.status(self)).collect()
    }

    fn describe_address(&self, remote: &TransportAddr, local: &iroh::endpoint::LocalTransportAddr, selected: bool, rtt_ms: u64) -> ConnectionPath {
        let mut row = ConnectionPath {
            kind: super::paths::kind(remote),
            selected,
            address: String::new(),
            rtt_ms,
            local_ip: None,
            direct_route: None,
            turn_url: None,
        };
        row.address = match remote {
            TransportAddr::Ip(a) => {
                if let iroh::endpoint::LocalTransportAddr::Ip(ip) = local {
                    row.local_ip = *ip;
                }
                row.direct_route = Some(EgressRoute::System);
                a.to_string()
            }
            TransportAddr::Relay(url) => url.to_string(),
            TransportAddr::Custom(a) if row.kind == PathKind::Direct => {
                row.direct_route = Some(EgressRoute::Bypass);
                row.local_ip = self.direct.as_ref().and_then(|net| net.local_ip(a));
                super::direct::address(a).map(|ip| ip.to_string()).unwrap_or_default()
            }
            TransportAddr::Custom(a) if row.kind == PathKind::Turn => {
                row.turn_url = self.turn.as_ref().and_then(|turn| turn.carrier(a));
                super::turn::address(a).map(|ip| ip.to_string()).unwrap_or_default()
            }
            TransportAddr::Custom(a) if a.id() == super::aux_relay::ID => {
                let peer = self.conn.remote_id();
                row.local_ip = self.aux_relay.as_ref().and_then(|r| r.local_ip(peer, a));
                self.aux_relay
                    .as_ref()
                    .and_then(|r| r.url(peer, a))
                    .map(|url| url.to_string())
                    .unwrap_or_default()
            }
            _ => remote.to_string(),
        };
        row
    }

    fn physical_status(&self, conn: &Connection, telemetry: &ConnectionTelemetry, since: i64, protocol: &str, streams: BTreeMap<StreamKind, usize>) -> PeerConnection {
        let path_candidates: Vec<_> = telemetry.paths(conn, SNAPSHOT_MAX_AGE).iter()
            .map(|p| self.describe_address(&p.remote, &p.local, p.selected, p.stats.rtt.as_millis() as u64))
            .collect();
        let selected = path_candidates.iter().find(|p| p.selected);
        let (sent_bytes, received_bytes) = telemetry.wire_bytes(conn);
        PeerConnection {
            protocol: protocol.into(),
            connection_id: Some(conn.stable_id() as u64),
            path: selected.map_or(PathKind::Selecting, |p| p.kind),
            address: selected.map(|p| p.address.clone()),
            rtt_ms: selected.map(|p| p.rtt_ms),
            path_candidates,
            traffic: Some(ConnectionTraffic {
                connected_at_ms: since,
                sent_bytes,
                received_bytes,
            }),
            streams,
        }
    }
}
impl PeerSession for NativeSession {
    type Stream = NativeStream;
    fn peer_id(&self) -> String {
        self.conn.remote_id().to_string()
    }
    async fn open(&self, request: impl Into<StreamRequest> + Send) -> Result<NativeStream> {
        let (kind, priority, direction) = match request.into() {
            StreamRequest::ServiceProbe => (StreamKind::Services, priority::CONTROL, None),
            StreamRequest::File { direction } => (
                StreamKind::Files,
                stream_priority(StreamKind::Files),
                Some(direction),
            ),
            StreamRequest::Kind(kind) => (kind, stream_priority(kind), None),
        };
        if !is_low_latency_priority(priority)
            && let Some(stream) = self.try_open_auxiliary(kind, priority, direction).await
        {
            return Ok(stream);
        }
        self.open_on_with_priority(&self.conn, kind, None, priority)
            .await
    }
}

impl NativeSession {
    async fn open_on_with_priority(
        &self, conn: &Connection, kind: StreamKind, bulk: Option<bulk::Lease>, priority: i32,
    ) -> Result<NativeStream> {
        timeout(CONNECT_TIMEOUT, async {
            let (mut tx, rx) = conn.open_bi().await.map_err(|error| match error {
                // A local retirement can race the lookup of the current connection.
                iroh::endpoint::ConnectionError::LocallyClosed =>
                    std::io::Error::new(std::io::ErrorKind::NotConnected, error),
                other => std::io::Error::from(other),
            })?;
            let _ = tx.set_priority(priority);
            kind.write(&mut tx).await?;
            Ok(self.stream(kind, rx, tx, bulk, priority))
        })
        .await
        .context("opening peer stream timed out")?
    }
}

#[derive(Clone, Debug, Default)]
enum SlotState {
    #[default]
    Disconnected,
    Initializing,
    Connected(NativeSession),
    Reconnecting,
    Stopping,
}

impl SlotState {
    fn phase(&self) -> ConnectionPhase {
        match self {
            Self::Disconnected => ConnectionPhase::Disconnected,
            Self::Initializing => ConnectionPhase::Initializing,
            Self::Connected(session) if session.conn.close_reason().is_none() => {
                ConnectionPhase::Connected
            }
            Self::Connected(_) => ConnectionPhase::Disconnected,
            Self::Reconnecting => ConnectionPhase::Reconnecting,
            Self::Stopping => ConnectionPhase::Stopping,
        }
    }

    fn live(&self) -> Option<NativeSession> {
        match self {
            Self::Connected(session) if session.conn.close_reason().is_none() => {
                Some(session.clone())
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct PhaseEvents(watch::Sender<u64>);

impl PhaseEvents {
    fn notify(&self) {
        self.0.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.0.subscribe()
    }
}

#[derive(Debug, Default)]
struct Slot {
    state: watch::Sender<SlotState>,
    dial: AsyncMutex<()>,
    admission: AsyncMutex<()>,
}

struct PhaseGuard {
    slot: Arc<Slot>,
    expected: ConnectionPhase,
    phases: PhaseEvents,
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        let mut changed = false;
        self.slot.state.send_if_modified(|state| {
            if state.phase() == self.expected
                && state.phase().apply(ConnectionEvent::Closed)
                    == Some(ConnectionPhase::Disconnected)
            {
                *state = SlotState::Disconnected;
                changed = true;
                true
            } else {
                false
            }
        });
        if changed {
            self.phases.notify();
        }
    }
}

impl Slot {
    fn phase(&self) -> ConnectionPhase {
        self.state.borrow().phase()
    }

    fn live(&self) -> Option<NativeSession> {
        self.state.borrow().live()
    }

    fn begin_event(
        self: &Arc<Self>,
        event: ConnectionEvent,
        phases: &PhaseEvents,
    ) -> Result<PhaseGuard> {
        let current = self.phase();
        let next = current
            .apply(event)
            .with_context(|| format!("invalid connection transition {current:?} + {event:?}"))?;
        let slot_state = match next {
            ConnectionPhase::Initializing => SlotState::Initializing,
            ConnectionPhase::Reconnecting => SlotState::Reconnecting,
            ConnectionPhase::Stopping => SlotState::Stopping,
            ConnectionPhase::Disconnected => SlotState::Disconnected,
            ConnectionPhase::Connected => {
                anyhow::bail!("Connected requires a NativeSession")
            }
        };
        self.state.send_replace(slot_state);
        phases.notify();
        Ok(PhaseGuard {
            slot: self.clone(),
            expected: next,
            phases: phases.clone(),
        })
    }

    fn clear(&self, session: &NativeSession, changes: &PeerChanges, phases: &PhaseEvents) {
        let mut changed = false;
        self.state.send_if_modified(|state| {
            if matches!(
                state,
                SlotState::Connected(s) if s.conn.stable_id() == session.conn.stable_id()
            ) {
                *state = SlotState::Disconnected;
                changes.record(session.conn.remote_id());
                changed = true;
                true
            } else {
                false
            }
        });
        if changed {
            phases.notify();
        }
    }

    fn retire(&self, session: &NativeSession, changes: &PeerChanges, phases: &PhaseEvents) -> bool {
        let mut retired = None;
        self.state.send_if_modified(|state| {
            let phase = state.phase();
            if let SlotState::Connected(current) = state
                && current.conn.stable_id() == session.conn.stable_id()
                && phase.apply(ConnectionEvent::BeginStop) == Some(ConnectionPhase::Stopping)
            {
                retired = Some(current.clone());
                *state = SlotState::Stopping;
                true
            } else {
                false
            }
        });
        let Some(current) = retired else {
            return false;
        };
        phases.notify();
        current.close_unresponsive();
        self.state.send_if_modified(|state| {
            if matches!(state, SlotState::Stopping)
                && state.phase().apply(ConnectionEvent::Closed)
                    == Some(ConnectionPhase::Disconnected)
            {
                *state = SlotState::Disconnected;
                true
            } else {
                false
            }
        });
        changes.record(current.conn.remote_id());
        phases.notify();
        true
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct PeerChanges(watch::Sender<BTreeMap<String, i64>>);

impl PeerChanges {
    fn record(&self, id: EndpointId) {
        self.0.send_modify(|times| {
            times.insert(id.to_string(), unix_time_ms());
        });
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<BTreeMap<String, i64>> {
        self.0.subscribe()
    }
}

#[derive(Debug)]
pub(super) struct Connections {
    pub(super) journal: Journal,
    endpoint: Endpoint,
    slots: Mutex<BTreeMap<EndpointId, Arc<Slot>>>,
    config: watch::Receiver<Arc<Config>>,
    incoming: mpsc::Sender<IncomingStream<NativeSession>>,
    peer_addresses: mpsc::Sender<EndpointTicket>,
    pub(super) changes: PeerChanges,
    pub(super) phase_events: PhaseEvents,
    pub(super) local_info: watch::Sender<DeviceInfo>,
    pub(super) peer_info: watch::Sender<super::PeerDeviceInfo>,
    headers: Arc<Semaphore>,
    bulk_budget: Arc<Semaphore>,
    turn: Option<super::turn::Network>,
    direct: Option<super::direct::DirectUdp>,
    aux_relay: Option<super::aux_relay::AuxRelay>,
    multi_routes: super::egress::Routes,
    monitor_direct_bypass: bool,
    relay_status: watch::Receiver<Vec<paxri_core::connection::RelayNodeStatus>>,
    policy: super::paths::Policy,
}
impl Connections {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        endpoint: Endpoint,
        config: watch::Receiver<Arc<Config>>,
        incoming: mpsc::Sender<IncomingStream<NativeSession>>,
        peer_addresses: mpsc::Sender<EndpointTicket>,
        local_info: DeviceInfo,
        turn: Option<super::turn::Network>,
        direct: Option<super::direct::DirectUdp>,
        aux_relay: Option<super::aux_relay::AuxRelay>,
        multi_routes: super::egress::Routes,
        monitor_direct_bypass: bool,
        relay_status: watch::Receiver<Vec<paxri_core::connection::RelayNodeStatus>>,
        policy: super::paths::Policy,
        journal: Journal,
    ) -> Self {
        Self {
            endpoint,
            direct,
            aux_relay,
            multi_routes,
            monitor_direct_bypass,
            relay_status,
            policy,
            turn,
            peer_addresses,
            slots: Default::default(),
            changes: PeerChanges::default(),
            phase_events: PhaseEvents::default(),
            journal,
            local_info: watch::channel(local_info).0,
            peer_info: Default::default(),
            config,
            incoming,
            headers: Arc::new(Semaphore::new(256)),
            bulk_budget: Arc::new(Semaphore::new(4)),
        }
    }
    pub(super) fn network_topology(&self) -> &super::telemetry::NetworkTelemetry {
        self.multi_routes.topology()
    }

    fn paired_slot(&self, id: EndpointId) -> Result<Arc<Slot>> {
        let grants = self.config.borrow();
        anyhow::ensure!(grants.is_paired(&id.to_string()), "peer not paired");
        Ok(self
            .slots
            .lock()
            .expect("peer sessions")
            .entry(id)
            .or_default()
            .clone())
    }
    pub(super) fn live(&self, id: EndpointId) -> Option<NativeSession> {
        self.slots.lock().expect("peer sessions").get(&id)?.live()
    }

    pub(super) fn phase(&self, id: EndpointId) -> ConnectionPhase {
        self.slots
            .lock()
            .expect("peer sessions")
            .get(&id)
            .map_or(ConnectionPhase::Disconnected, |slot| slot.phase())
    }

    pub(super) fn state_snapshot(&self, id: EndpointId) -> (ConnectionPhase, Option<u64>) {
        let Some(slot) = self.slots.lock().expect("peer sessions").get(&id).cloned() else {
            return (ConnectionPhase::Disconnected, None);
        };
        let state = slot.state.borrow();
        let phase = state.phase();
        let conn_id = state.live().map(|s| s.id() as u64);
        (phase, conn_id)
    }

    pub(super) fn retire(&self, id: EndpointId, session: &NativeSession) -> bool {
        let slot = self.slots.lock().expect("peer sessions").get(&id).cloned();
        slot.is_some_and(|slot| slot.retire(session, &self.changes, &self.phase_events))
    }

    pub(super) fn forget(&self, id: EndpointId) {
        let slot = self.slots.lock().expect("peer sessions").remove(&id);
        if let Some(SlotState::Connected(session)) =
            slot.map(|slot| slot.state.send_replace(SlotState::Stopping))
        {
            session.conn.close(1u32.into(), b"device unpaired");
        }
        self.peer_info.send_if_modified(|info| info.remove(&id.to_string()).is_some());
        self.changes.0.send_modify(|times| {
            times.remove(&id.to_string());
        });
        self.phase_events.notify();
    }

    pub(super) fn snapshot(&self) -> BTreeMap<EndpointId, Vec<PeerConnection>> {
        self.slots
            .lock()
            .expect("peer sessions")
            .iter()
            .filter_map(|(id, slot)| Some((*id, slot.live()?.connection_statuses())))
            .collect()
    }
    pub(super) async fn get(
        self: &Arc<Self>,
        ep: &Endpoint,
        addr: EndpointAddr,
    ) -> Result<NativeSession> {
        self.dial(ep, addr, true).await
    }

    /// Background presence probe that leaves an offline peer in `Disconnected`
    /// instead of flashing `Initializing` ("Connecting…") in the UI while dialing.
    pub(super) async fn probe(
        self: &Arc<Self>,
        ep: &Endpoint,
        addr: EndpointAddr,
    ) -> Result<NativeSession> {
        self.dial(ep, addr, false).await
    }

    async fn dial(
        self: &Arc<Self>,
        ep: &Endpoint,
        addr: EndpointAddr,
        publish_phase: bool,
    ) -> Result<NativeSession> {
        let slot = self.paired_slot(addr.id)?;
        if let Some(s) = slot.live() {
            return Ok(s);
        }
        let mut selected = slot.state.subscribe();
        let ready = async {
            let current = selected.wait_for(|s| s.live().is_some()).await?;
            Ok(current.live().expect("selected session"))
        };
        let dial = async {
            let _dial = slot.dial.lock().await;
            if let Some(current) = slot.live() {
                return Ok(current);
            }
            let _phase = if publish_phase {
                Some(slot.begin_event(ConnectionEvent::BeginInitialize, &self.phase_events)?)
            } else {
                anyhow::ensure!(
                    slot.phase() != ConnectionPhase::Stopping,
                    "peer connection is stopping"
                );
                None
            };
            let conn = super::addresses::dial(ep, addr, PROTOCOL).await.context(
                "shared peer protocol handshake failed; both gateways must support paxri/session/1"
            )?;
            let pool = self.clone();
            // A cancelled request must not cancel admission on the connection its peer may select.
            tokio::spawn(async move { pool.admit(conn).await }).await??;
            slot.live().context("peer session closed during admission")
        };
        timeout(CONNECT_TIMEOUT, async {
            tokio::select! {
                biased;
                result = ready => result,
                result = dial => result,
            }
        })
        .await
        .context("connecting to paired device timed out")?
    }

    /// Refresh local network discovery, retire any existing session for this peer, and establish
    /// a fresh authenticated connection so path selection and holepunching renegotiate cleanly.
    pub(super) async fn reconnect(
        self: &Arc<Self>,
        ep: &Endpoint,
        addr: EndpointAddr,
    ) -> Result<NativeSession> {
        let slot = self.paired_slot(addr.id)?;
        timeout(CONNECT_TIMEOUT, async {
            let _dial = slot.dial.lock().await;
            ep.network_change().await;
            if let Some(previous) = slot.live() {
                previous.conn.close(0u32.into(), b"reconnecting");
                slot.clear(&previous, &self.changes, &self.phase_events);
            }
            let _phase = slot.begin_event(ConnectionEvent::BeginReconnect, &self.phase_events)?;
            let conn = super::addresses::dial(ep, addr, PROTOCOL).await.context(
                "shared peer protocol handshake failed; both gateways must support paxri/session/1",
            )?;
            let pool = self.clone();
            // A cancelled request must not cancel admission on the connection its peer may select.
            tokio::spawn(async move { pool.admit(conn).await }).await??;
            slot.live().context("peer session closed during admission")
        })
        .await
        .context("reconnecting to paired device timed out")?
    }

    async fn admit(&self, conn: Connection) -> Result<()> {
        let remote = conn.remote_id();
        let slot = match self.paired_slot(remote) {
            Ok(slot) => slot,
            Err(error) => {
                conn.close(1u32.into(), b"peer not paired");
                return Err(error);
            }
        };
        // Exactly one end serializes admission. Taking locks at both ends could deadlock
        // when each end simultaneously dials and accepts a different candidate.
        let selection = async {
            if self.endpoint.id() < remote {
                let _guard = slot.admission.lock().await;
                let previous = slot.live();
                let mut token = [0; 16];
                getrandom::fill(&mut token)
                    .map_err(|e| anyhow::anyhow!("generate session ID: {e}"))?;
                let (mut tx, mut rx) = conn.open_bi().await?;
                tx.write_all(&[u8::from(previous.is_some())]).await?;
                if let Some(existing) = &previous {
                    tx.write_all(&existing.token).await?;
                }
                tx.write_all(&token).await?;
                match rx.read_u8().await? {
                    0 => {
                        self.install(&slot, conn.clone(), token)?;
                        self.exchange_info(&slot, &conn, tx, rx);
                    }
                    1 if previous.is_some() => conn.close(0u32.into(), b"session already selected"),
                    _ => anyhow::bail!("invalid peer session acknowledgement"),
                }
            } else {
                let (mut tx, mut rx) = conn.accept_bi().await?;
                let reuse = match rx.read_u8().await? {
                    0 => false,
                    1 => {
                        let mut old = [0; 16];
                        rx.read_exact(&mut old).await?;
                        slot.live().is_some_and(|s| s.token == old)
                    }
                    _ => anyhow::bail!("invalid peer session selection"),
                };
                let mut token = [0; 16];
                rx.read_exact(&mut token).await?;
                if !reuse {
                    // Publish before acknowledging: a simultaneous dial at the selector can
                    // only propose this token after we have made it usable in both directions.
                    self.install(&slot, conn.clone(), token)?;
                }
                tx.write_all(&[u8::from(reuse)]).await?;
                if !reuse {
                    self.exchange_info(&slot, &conn, tx, rx);
                } else {
                    tx.finish()?;
                    // Keep the candidate alive until the selector consumes the acknowledgement.
                    conn.closed().await;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let result = timeout(CONNECT_TIMEOUT, selection)
            .await
            .context("peer session admission timed out")
            .and_then(|result| result);
        if result.is_err() {
            conn.close(2u32.into(), b"session admission failed");
        }
        result
    }

    fn exchange_info(&self, slot: &Arc<Slot>, conn: &Connection, tx: SendStream, rx: RecvStream) {
        let _ = tx.set_priority(priority::CONTROL);
        let slot = slot.clone();
        let conn = conn.clone();
        let local = self.local_info.subscribe();
        let android_access = (local.borrow().platform == paxri_config::DevicePlatform::Android)
            .then(|| (self.config.clone(), conn.remote_id().to_string()));
        let peers = self.peer_info.clone();
        let current_info = local.clone();
        let policy = self.policy.clone();
        let Some(session) = slot.live().filter(|s| s.id() == conn.stable_id()) else { return; };
        let telemetry = session.bulk.telemetry.clone();
        policy.admitted(conn.stable_id());
        let endpoint = self.endpoint.clone();
        let topology = self.network_topology().subscribe();
        tokio::spawn(async move {
            let (share, sharing) = watch::channel(false);
            let refresh = tokio::sync::Notify::new();
            let receive = super::device_info::receive(rx, |info, report, peer_topology| {
                // Only the currently selected connection may update this identity.
                if let Some(session) = slot.live()
                    && session.id() == conn.stable_id()
                {
                    let local_caps = current_info.borrow().capabilities;
                    session.bulk.update_peer_topology(
                        peer_topology.filter(|_| {
                            session.bulk.is_enabled() && local_caps.bulk_paths && info.capabilities.bulk_paths
                        }),
                        &session.journal,
                    );
                    let enabled = local_caps.relay_rtts && info.capabilities.relay_rtts;
                    share.send_if_modified(|old| {
                        let changed = *old != info.capabilities.relay_rtts;
                        *old = info.capabilities.relay_rtts;
                        changed
                    });
                    let changed = match (enabled, report) {
                        (true, Some(report)) => {
                            policy.update(session.id(), super::paths::received(report, unix_time_ms()));
                            true
                        }
                        (false, _) => policy.forget(session.id()),
                        (true, None) => false,
                    };
                    if changed {
                        refresh.notify_one();
                        if let Some(turn) = &session.turn {
                            turn.measurements_changed.notify_one();
                        }
                    }
                    if let Some(turn) = &session.turn { turn.capabilities(info.capabilities); }
                    super::device_info::record(&peers, conn.remote_id(), info);
                }
            });
            let check = async {
                use futures_util::StreamExt;
                let mut measurements = policy.subscribe();
                let mut path_events = std::pin::pin!(conn.path_events());
                let mut attempt: usize = 0;
                loop {
                    let paths = conn.paths();
                    let unselected = !paths.is_empty() && !paths.iter().any(|p| p.is_selected());
                    // Refresh idle direct RTTs more often while a relay carries the data.
                    let relayed = paths.iter().any(|p| p.is_selected() && super::paths::kind(p.remote_addr()) != PathKind::Direct);
                    let direct = paths.iter().any(|p| super::paths::kind(p.remote_addr()) == PathKind::Direct);
                    let interval = if unselected || policy.confirming(conn.stable_id()) {
                        std::time::Duration::from_millis(1200)
                    } else if relayed && direct {
                        std::time::Duration::from_secs(2)
                    } else {
                        std::time::Duration::from_secs(10)
                    };
                    let deadline = tokio::time::Instant::now() + interval;
                    let immediate = loop {
                        tokio::select! {
                            _ = tokio::time::sleep_until(deadline) => break false,
                            _ = refresh.notified() => break true,
                            res = measurements.changed() => { if res.is_err() { return; } break false },
                            event = path_events.next() => match event {
                                None => return,
                                Some(iroh::endpoint::PathEvent::Opened { .. } | iroh::endpoint::PathEvent::Lagged { .. }) => break true,
                                Some(_) => {}
                            },
                        }
                    };
                    let current_paths = conn.paths();
                    let still_unselected =
                        !current_paths.is_empty() && !current_paths.iter().any(|p| p.is_selected());
                    if immediate
                        || still_unselected
                        || current_paths.len() > 1
                        || (*sharing.borrow() && current_info.borrow().capabilities.relay_rtts)
                    {
                        policy.recheck(&endpoint, &conn, &telemetry, attempt).await;
                        attempt = attempt.wrapping_add(1);
                    }
                }
            };
            tokio::select! {
                _ = conn.closed() => {}
                _ = check => {}
                _ = super::device_info::publish(tx, local, policy.subscribe(), sharing.clone(), topology, android_access) => {}
                _ = receive => {}
            }
            policy.finished(conn.stable_id());
            if conn.close_reason().is_none() { policy.recheck(&endpoint, &conn, &telemetry, 0).await; }
        });
    }

    fn install(&self, slot: &Arc<Slot>, conn: Connection, token: [u8; 16]) -> Result<()> {
        // Hold the grant through publishing the session. Revocation either sees and
        // closes this connection or wins before a pending handshake can publish it.
        let grants = self.config.borrow();
        anyhow::ensure!(
            grants.is_paired(&conn.remote_id().to_string())
                && self
                    .slots
                    .lock()
                    .expect("peer sessions")
                    .get(&conn.remote_id())
                    .is_some_and(|current| Arc::ptr_eq(current, slot))
                && slot.phase().apply(ConnectionEvent::Established)
                    == Some(ConnectionPhase::Connected),
            "peer no longer paired"
        );
        let since = unix_time_ms();
        let journal = ConnectionLog::new(&self.journal, &conn, since);
        let bulk_enabled = self.local_info.borrow().capabilities.bulk_paths;
        let bulk = Arc::new(bulk::Bulk::new(
            bulk_enabled,
            self.endpoint.clone(),
            self.incoming.clone(),
            self.headers.clone(),
            self.bulk_budget.clone(),
            self.turn.clone(),
            self.direct.clone(),
            self.aux_relay.clone(),
            self.multi_routes.clone(),
            self.monitor_direct_bypass,
            self.relay_status.clone(),
        ));
        let session = NativeSession {
            journal: journal.clone(),
            direct: self.direct.clone(),
            aux_relay: self.aux_relay.clone(),
            turn: self.turn.clone().map(|net| super::turn::Session::new(
                net, self.endpoint.clone(), conn.clone(), self.policy.clone(), journal.clone(),
                bulk.telemetry.clone(),
            )),
            conn,
            token,
            bulk,
            connected_at_ms: since,
            activity: Default::default(),
            probe: Default::default(),
        };
        if self.monitor_direct_bypass
            && let Some(direct) = &self.direct
        {
            direct.monitor_peer(self.endpoint.clone(), session.conn.clone());
        }
        let old = slot.state.send_replace(SlotState::Connected(session.clone()));
        if old.live().is_none() {
            self.changes.record(session.conn.remote_id());
        }
        self.phase_events.notify();
        if let SlotState::Connected(old) = old {
            old.conn.close(0u32.into(), b"replaced session")
        }
        drop(grants);
        // A dial-only gateway has no address receiver. Its ephemeral socket must
        // not replace the peer's saved address for the resident gateway.
        if !self.peer_addresses.is_closed() {
            super::addresses::exchange(
                self.endpoint.clone(), session.conn.clone(), self.peer_addresses.clone(),
            );
        }
        session.observe_routes(session.conn.clone(), session.bulk.telemetry.clone(), journal, "Shared connection");
        if bulk_enabled {
            session.spawn_bulk_monitor();
        }
        let incoming = self.incoming.clone();
        let headers = self.headers.clone();
        let changes = self.changes.clone();
        let phases = self.phase_events.clone();
        let slot = slot.clone();
        tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            loop {
                tokio::select! {
                    _ = incoming.closed() => {
                        session.conn.close(0u32.into(), b"gateway stopped");
                        break;
                    }
                    _ = tasks.join_next(), if !tasks.is_empty() => {}
                    result = session.conn.accept_bi() => {
                        let Ok((tx, mut rx)) = result else { break };
                        let Ok(permit) = headers.clone().try_acquire_owned() else { continue };
                        let incoming = incoming.clone();
                        let session = session.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            let Ok(Ok(tag)) = timeout(CONNECT_TIMEOUT, rx.read_u8()).await else { return };
                            if tag == bulk::DELEGATE {
                                drop(_permit);
                                session.serve_bulk_delegate(tx, rx).await;
                            } else if tag == super::turn::TAG {
                                drop(_permit);
                                if let Some(turn) = &session.turn && let Err(err) = turn.accept(tx, rx).await {
                                    session.journal.turn(Level::Warn, format!("TURN offer ended for {}: {err:#}", session.conn.remote_id().fmt_short()));
                                }
                            } else if let Ok(kind) = StreamKind::from_tag(tag) {
                                let stream = session.stream(kind, rx, tx, None, incoming_stream_priority(kind));
                                let _ = incoming.send(IncomingStream { session, kind, stream }).await;
                            }
                        });
                    }
                }
            }
            slot.clear(&session, &changes, &phases);
        });
        Ok(())
    }
}

impl ProtocolHandler for Connections {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let result = if conn.alpn() == bulk::PROTOCOL {
            self.accept_bulk(conn).await
        } else {
            self.admit(conn).await
        };
        result
            .map_err(|e| AcceptError::from_boxed(e.into()))
    }
    async fn shutdown(&self) {
        for slot in self.slots.lock().expect("peer sessions").values() {
            let old = slot.state.send_replace(SlotState::Stopping);
            if let SlotState::Connected(session) = old {
                session.conn.close(0u32.into(), b"gateway stopped");
                self.changes.record(session.conn.remote_id());
            }
        }
        self.phase_events.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{
        RelayMode,
        endpoint::{PortmapperConfig, presets},
        protocol::Router,
    };
    use std::{net::Ipv4Addr, time::Duration};
    use tokio::io::AsyncWriteExt;

    async fn endpoint() -> Result<Endpoint> {
        Ok(Endpoint::builder(presets::Minimal)
            .bind_addr((Ipv4Addr::LOCALHOST, 0))?
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled)
            .bind()
            .await?)
    }

    fn pool(
        local: &Endpoint,
        remote: &Endpoint,
    ) -> (
        Arc<Connections>,
        mpsc::Receiver<IncomingStream<NativeSession>>,
        watch::Sender<Arc<Config>>,
    ) {
        let config = paxri_config::parse(&format!(
            "version=1\n[peers.peer]\nendpoint_id=\"{}\"",
            remote.id()
        ))
        .unwrap();
        let (grants, config) = watch::channel(Arc::new(config));
        let (tx, rx) = mpsc::channel(4);
        (
            Arc::new(Connections::new(
                local.clone(),
                config,
                tx,
                mpsc::channel(8).0,
                DeviceInfo {
                    platform: paxri_config::DevicePlatform::Linux,
                    capabilities: Default::default(),
                    device_name: None,
                },
                None,
                None,
                None,
                Default::default(),
                false,
                watch::channel(Vec::new()).1,
                Default::default(),
                Default::default(),
            )),
            rx,
            grants,
        )
    }

    fn transport_for_peer(local: &Endpoint, remote: &Endpoint, connections: Arc<Connections>,
        config: watch::Sender<Arc<Config>>) -> Arc<super::super::NativeTransport> {
        Arc::new(super::super::NativeTransport {
            directory: crate::directory::Directory::start(std::path::Path::new("unused"), Some(&[]), false),
            endpoint: local.clone(),
            relay_status: watch::Sender::new(Vec::new()),
            turn_probes: Default::default(),
            connections,
            config,
            peers: std::sync::RwLock::new(BTreeMap::from([("peer".into(), remote.addr())])),
            presence_refresh: Default::default(),
            query_limits: Default::default(),
        })
    }

    #[tokio::test]
    async fn admitted_peers_promote_a_common_non_home_relay_on_the_same_stream() -> Result<()> {
        use crate::gateway::paths::Policy;
        use iroh::RelayUrl;
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use paxri_core::connection::RelayNodeStatus;

        async fn relay(
            initial_delay: Duration,
        ) -> Result<(Server, RelayUrl, watch::Sender<Duration>, tokio::task::JoinHandle<()>)> {
            use tokio::net::{TcpListener, TcpStream};
            async fn delayed_copy(
                mut rx: impl AsyncRead + Unpin,
                mut tx: impl AsyncWrite + Unpin,
                delay: watch::Receiver<Duration>,
            ) -> Result<()> {
                let mut buf = [0; 32768];
                loop {
                    let n = rx.read(&mut buf).await?;
                    if n == 0 {
                        return Ok(());
                    }
                    let d = *delay.borrow();
                    if !d.is_zero() {
                        tokio::time::sleep(d).await;
                    }
                    tx.write_all(&buf[..n]).await?;
                }
            }
            let mut config = ServerConfig::default();
            config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
            let server = Server::spawn(config).await?;
            let dest = server.http_addr().unwrap();
            let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let url = format!("http://{}", proxy.local_addr()?).parse()?;
            let (delay, rx) = watch::channel(initial_delay);
            let task = tokio::spawn(async move {
                let mut copies = JoinSet::new();
                while let Ok((client, _)) = proxy.accept().await {
                    let rx = rx.clone();
                    copies.spawn(async move {
                        let server = TcpStream::connect(dest).await?;
                        let (cr, cw) = client.into_split();
                        let (sr, sw) = server.into_split();
                        tokio::select! {
                            r = delayed_copy(cr, sw, rx.clone()) => r,
                            r = delayed_copy(sr, cw, rx) => r,
                        }
                    });
                }
            });
            Ok((server, url, delay, task))
        }

        let (first, home, home_delay, home_proxy) = relay(Duration::from_millis(20)).await?;
        let (second, shared, shared_delay, shared_proxy) = relay(Duration::ZERO).await?;
        let policy_a = Policy::default();
        let policy_b = Policy::default();
        let bind = |policy: &Policy| Endpoint::builder(presets::Minimal)
            .clear_ip_transports().relay_mode(RelayMode::custom([home.clone()]))
            .path_selector(Arc::new(policy.clone())).bind();
        let (a, b) = tokio::try_join!(bind(&policy_a), bind(&policy_b))?;
        timeout(Duration::from_secs(8), async { tokio::join!(a.online(), b.online()) }).await?;
        let (mut pa, _rx_a, config_a) = pool(&a, &b);
        let (mut pb, mut rx_b, _gb) = pool(&b, &a);
        let rows = |near: u64, far: u64| [(&home, near), (&shared, far)].map(|(url, ms)| RelayNodeStatus {
            url: url.clone().into(), connected: false, checked_at_ms: Some(unix_time_ms()),
            rtt_ms: Some(ms), routes: None,
        }).to_vec();
        let local_a = watch::Sender::new(rows(40, 1));
        let local_b = watch::Sender::new(rows(40, 1));
        let turn = watch::Sender::new(Default::default());
        policy_a.monitor(a.clone(), local_a.subscribe(), turn.subscribe());
        policy_b.monitor(b.clone(), local_b.subscribe(), turn.subscribe());
        Arc::get_mut(&mut pa).unwrap().policy = policy_a;
        Arc::get_mut(&mut pb).unwrap().policy = policy_b;
        pa.local_info.send_modify(|i| i.capabilities.relay_rtts = true);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();
        let session = pa.get(&a, b.addr()).await?;
        let mut stream = session.open(StreamKind::Terminal).await?;
        stream.write_u8(7).await?;
        let mut peer = rx_b.recv().await.context("missing stream")?.stream;
        assert_eq!(peer.read_u8().await?, 7);
        assert_eq!(session.status().address, Some(home.to_string()));
        // A legacy capability set can serve traffic. New measurements become usable live.
        pb.local_info.send_modify(|i| i.capabilities.relay_rtts = true);
        async fn wait_for_relay(session: &NativeSession, url: &RelayUrl, limit: Duration) -> Result<()> {
            use futures_util::StreamExt;
            let addr = TransportAddr::Relay(url.clone());
            let mut paths = std::pin::pin!(session.conn.paths_stream());
            timeout(limit, async {
                while let Some(paths) = paths.next().await {
                    if paths.iter().any(|p| p.is_selected() && p.remote_addr() == &addr) { return Ok(()); }
                }
                anyhow::bail!("connection closed")
            }).await?
        }
        wait_for_relay(&session, &shared, Duration::from_secs(16)).await.context("faster shared relay wins")?;
        peer.write_u8(8).await?;
        assert_eq!(stream.read_u8().await?, 8);
        // The desktop's periodic shell-capability refresh must preserve transport capabilities.
        let transport = transport_for_peer(&a, &b, pa.clone(), config_a);
        transport.set_capabilities(Default::default());
        assert!(pa.local_info.borrow().capabilities.relay_rtts);
        // Degrade the shared relay and improve home; after the 15 s min-RTT window expires, traffic returns to home.
        home_delay.send_replace(Duration::ZERO);
        shared_delay.send_replace(Duration::from_millis(20));
        local_b.send_replace(rows(1, 40));
        wait_for_relay(&session, &home, Duration::from_secs(35)).await.context("degraded shared relay yields to home")?;
        stream.write_u8(9).await?;
        assert_eq!(peer.read_u8().await?, 9);
        tokio::try_join!(ra.shutdown(), rb.shutdown())?;
        home_proxy.abort();
        shared_proxy.abort();
        first.shutdown().await?;
        second.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn unanswered_health_probe_retires_unresponsive_connection() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, config_a) = pool(&a, &b);
        let (pb, mut at_b, _) = pool(&b, &a);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb).spawn();
        let transport = transport_for_peer(&a, &b, pa.clone(), config_a);
        timeout(Duration::from_secs(10), async {
            let session = pa.get(&a, b.addr()).await?;
            let mut probe = transport.start_connection_probe(&session);
            let _unanswered = at_b.recv().await.context("missing health probe")?;
            assert_eq!(*probe.wait_for(Option::is_some).await?, Some(false));
            assert!(pa.live(b.id()).is_none());
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Disconnected);
            anyhow::Ok(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_health_checks_share_one_device_info_stream() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, config_a) = pool(&a, &b);
        let (pb, mut at_b, config_b) = pool(&b, &a);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb).spawn();
        let transport = transport_for_peer(&a, &b, pa.clone(), config_a);
        timeout(Duration::from_secs(10), async {
            let session = pa.get(&a, b.addr()).await?;
            let first = transport.start_connection_probe(&session);
            let mut second = transport.start_connection_probe(&session);
            assert!(first.same_channel(&second));
            drop(first);
            let request = at_b.recv().await.context("Missing probe")?;
            assert_eq!(request.kind, StreamKind::Services);
            paxri_core::serve_device_info(|| config_b.borrow().clone(), &request.session.peer_id(), request.stream).await?;
            assert_eq!(*second.wait_for(Option::is_some).await?, Some(true));
            assert!(at_b.try_recv().is_err());
            anyhow::Ok(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn device_recovers_after_failed_dials_without_reopening_terminal_streams() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _streams_a, grants) = pool(&a, &b);
        let (pb, mut streams_b, _grants_b) = pool(&b, &a);
        b.set_alpns(vec![PROTOCOL.to_vec()]);
        let client = transport_for_peer(&a, &b, pa.clone(), grants);
        let announce = tokio::spawn(client.clone().announce_presence());
        let next = || async {
            b.accept()
                .await
                .context("endpoint closed")?
                .await
                .map_err(anyhow::Error::from)
        };
        let mut selected = pa.paired_slot(b.id())?.state.subscribe();
        timeout(Duration::from_secs(25), async {
            pb.admit(next().await?).await?;
            let first = selected
                .wait_for(|s| s.live().is_some())
                .await?
                .live()
                .unwrap();
            let mut terminal = first.open(StreamKind::Terminal).await?;
            let remote_terminal = streams_b.recv().await.unwrap();
            assert_eq!(remote_terminal.kind, StreamKind::Terminal);
            first.conn.close(0u32.into(), b"link lost");
            selected.wait_for(|s| s.live().is_none()).await?;
            // Only A initiates connections. B stays at the same address, refuses two
            // attempts, then accepts the next retry without notifying A.
            for _ in 0..2 {
                next().await?.close(1u32.into(), b"unavailable");
            }
            pb.admit(next().await?).await?;
            let restored = selected
                .wait_for(|s| s.live().is_some())
                .await?
                .live()
                .unwrap();
            assert_ne!(restored.token, first.token);
            assert!(terminal.read_u8().await.is_err());
            assert!(restored.status().streams.is_empty());
            assert!(streams_b.try_recv().is_err());
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        a.close().await;
        b.close().await;
        announce.await?;
        Ok(())
    }

    #[tokio::test]
    async fn stale_auxiliary_cannot_replace_the_session() -> Result<()> {
        use paxri_core::session::FileDirection;
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, _grants_a) = pool(&a, &b);
        let (pb, mut at_b, _grants_b) = pool(&b, &a);
        pb.local_info.send_modify(|info| info.capabilities.bulk_paths = true);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone())
            .accept(PROTOCOL, pb.clone())
            .accept(BULK_PROTOCOL, pb)
            .spawn();
        timeout(Duration::from_secs(10), async {
            let session = pa.get(&a, b.addr()).await?;
            let extra = a.connect(b.addr(), BULK_PROTOCOL).await?;
            let (mut tx, _rx) = extra.open_bi().await?;
            let mut stale = session.token;
            stale[0] ^= 1;
            // Keep the control frame valid so rejection specifically exercises the stale token.
            let hello = serde_json::to_vec(&serde_json::json!({
                "token": stale,
                "local_alt_interfaces": 0,
            }))?;
            tx.write_u16(hello.len() as u16).await?;
            tx.write_all(&hello).await?;
            extra.closed().await;
            let mut file = session.open(StreamRequest::File { direction: FileDirection::Download }).await?;
            file.write_u8(42).await?;
            let mut received = at_b.recv().await.context("file not dispatched")?;
            assert_eq!(received.kind, StreamKind::Files);
            assert_eq!(received.stream.read_u8().await?, 42);
            assert_eq!(session.connection_statuses().len(), 1);
            assert!(pa.live(b.id()).unwrap().same_connection(&session));
            anyhow::Ok(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn android_shell_grants_update_the_live_peer_without_reconnecting() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, _grants_a) = pool(&a, &b);
        let (pb, _at_b, grants) = pool(&b, &a);
        pb.local_info.send_modify(|info| {
            info.platform = paxri_config::DevicePlatform::Android;
            info.capabilities.shell = true;
            info.capabilities.exec = true;
            info.capabilities.managed_terminals = true;
            info.capabilities.terminal_heartbeat = true;
        });
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();
        timeout(Duration::from_secs(8), async {
            let mut remote_info = pa.peer_info.subscribe();
            let session = pa.get(&a, b.addr()).await?;
            let id = b.id().to_string();
            for grant in [false, true, false] {
                let config = paxri_config::parse(&format!(
                    "version=1\n[peers.peer]\nendpoint_id='{}'\n[peers.peer.permissions]\nandroid_shell={grant}",
                    a.id()
                )).unwrap();
                grants.send_replace(Arc::new(config));
                remote_info.wait_for(|all| all.get(&id).is_some_and(|info| {
                    let caps = info.capabilities;
                    caps.shell == grant && caps.managed_terminals == grant
                        && caps.terminal_heartbeat == grant && caps.exec == grant
                })).await?;
                assert!(pa.live(b.id()).unwrap().same_connection(&session));
            }
            anyhow::Ok(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn simultaneous_dials_select_one_connection_for_both_directions() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, mut at_a, _grants_a) = pool(&a, &b);
        let (pb, mut at_b, _grants_b) = pool(&b, &a);
        let ra = Router::builder(a.clone())
            .accept(PROTOCOL, pa.clone())
            .spawn();
        let rb = Router::builder(b.clone())
            .accept(PROTOCOL, pb.clone())
            .spawn();
        timeout(Duration::from_secs(8), async {
            // Force two actual QUIC handshakes before either outgoing candidate is admitted.
            let (out_a, out_b) =
                tokio::try_join!(a.connect(b.addr(), PROTOCOL), b.connect(a.addr(), PROTOCOL))?;
            tokio::try_join!(pa.admit(out_a.clone()), pb.admit(out_b.clone()))?;
            assert_ne!(
                out_a.close_reason().is_some(),
                out_b.close_reason().is_some()
            );
            let sa = pa.get(&a, b.addr()).await?;
            let sb = pb.get(&b, a.addr()).await?;
            assert_eq!(sa.token, sb.token);
            let mut terminal = sa.open(StreamKind::Terminal).await?;
            let mut host = at_b.recv().await.unwrap();
            let mut command = sb.open(StreamKind::Command).await?;
            let mut client = at_a.recv().await.unwrap();
            assert_eq!(host.kind, StreamKind::Terminal);
            assert_eq!(client.kind, StreamKind::Command);
            let mut remote_info = pa.peer_info.subscribe();
            let id = b.id().to_string();
            remote_info.wait_for(|all| all.contains_key(&id)).await?;
            let android = DeviceInfo {
                device_name: Some("Z Flip3".to_owned()),
                platform: paxri_config::DevicePlatform::Android,
                capabilities: Default::default(),
            };
            pb.local_info.send_replace(android.clone());
            remote_info.wait_for(|all| all.get(&id) == Some(&android)).await?;
            let upgraded = DeviceInfo {
                capabilities: paxri_config::DeviceCapabilities { shell: true, exec: true, managed_terminals: true, terminal_heartbeat: true, terminal_forwarding: true, terminal_forwarding_info: true, forward_rules: Some(true), create_forward_rules: true, udp_forwarding: true, dual_forwarding: true, bulk_paths: true, ..Default::default() },
                ..android
            };
            pb.local_info.send_replace(upgraded.clone());
            remote_info.wait_for(|all| all.get(&id) == Some(&upgraded)).await?;
            assert_eq!(pa.live(b.id()).unwrap().token, sa.token);
            host.stream.write_u8(37).await?;
            assert_eq!(terminal.read_u8().await?, 37);
            drop((terminal, host));
            client.stream.write_u8(23).await?;
            assert_eq!(command.read_u8().await?, 23);
            assert_eq!(
                sa.status().streams,
                BTreeMap::from([(StreamKind::Command, 1)])
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_replaces_existing_session_from_either_side() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, mut at_a, _grants_a) = pool(&a, &b);
        let (pb, mut at_b, _grants_b) = pool(&b, &a);
        let ra = Router::builder(a.clone())
            .accept(PROTOCOL, pa.clone())
            .spawn();
        let rb = Router::builder(b.clone())
            .accept(PROTOCOL, pb.clone())
            .spawn();
        timeout(Duration::from_secs(12), async {
            let initial = pa.get(&a, b.addr()).await?;
            assert_eq!(pb.get(&b, a.addr()).await?.token, initial.token);

            // Reconnect initiated by endpoint A replaces the live session on both sides.
            let second = pa.reconnect(&a, b.addr()).await?;
            assert!(!second.same_connection(&initial));
            assert_eq!(pb.get(&b, a.addr()).await?.token, second.token);
            let mut tx = second.open(StreamKind::Command).await?;
            let mut rx = at_b.recv().await.unwrap();
            tx.write_u8(41).await?;
            assert_eq!(rx.stream.read_u8().await?, 41);
            drop((tx, rx));

            // Reconnect initiated by endpoint B (the opposite ID ordering) also replaces cleanly.
            let third = pb.reconnect(&b, a.addr()).await?;
            assert!(!third.same_connection(&second));
            assert_eq!(pa.get(&a, b.addr()).await?.token, third.token);
            let mut tx = third.open(StreamKind::Command).await?;
            let mut rx = at_a.recv().await.unwrap();
            tx.write_u8(53).await?;
            assert_eq!(rx.stream.read_u8().await?, 53);
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn retire_and_shutdown_enforce_stopping_and_disconnected_phases() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, _grants_a) = pool(&a, &b);
        let (pb, _at_b, _grants_b) = pool(&b, &a);
        let ra = Router::builder(a.clone())
            .accept(PROTOCOL, pa.clone())
            .spawn();
        let rb = Router::builder(b.clone())
            .accept(PROTOCOL, pb.clone())
            .spawn();
        timeout(Duration::from_secs(10), async {
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Disconnected);
            let session = pa.get(&a, b.addr()).await?;
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Connected);
            assert!(pa.retire(b.id(), &session));
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Disconnected);
            assert!(pa.live(b.id()).is_none());
            // Retiring the already-retired session is a no-op.
            assert!(!pa.retire(b.id(), &session));
            // Re-establishing after retire succeeds cleanly.
            let fresh = pa.get(&a, b.addr()).await?;
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Connected);
            assert!(!fresh.same_connection(&session));
            // Shutdown moves the slot into Stopping and prevents late installs.
            pa.shutdown().await;
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Stopping);
            assert!(pa.live(b.id()).is_none());
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn offline_peer_stops_background_polling_and_stays_disconnected_until_peer_connects() -> Result<()> {
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _streams_a, grants_a) = pool(&a, &b);
        let (pb, _streams_b, _grants_b) = pool(&b, &a);
        b.set_alpns(vec![PROTOCOL.to_vec()]);
        let ra = Router::builder(a.clone())
            .accept(PROTOCOL, pa.clone())
            .spawn();
        let client = transport_for_peer(&a, &b, pa.clone(), grants_a);
        let announce = tokio::spawn(client.clone().announce_presence());
        timeout(Duration::from_secs(12), async {
            // B rejects A's single initial startup probe; A must not flash `Initializing`.
            let initial = b
                .accept()
                .await
                .context("endpoint closed")?
                .await?;
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Disconnected);
            initial.close(1u32.into(), b"offline");

            // After the initial probe fails, A must not keep polling B.
            assert!(
                timeout(Duration::from_secs(4), b.accept()).await.is_err(),
                "offline peer should not be polled repeatedly after initial probe"
            );
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Disconnected);

            // When B comes online and initiates a connection itself, A accepts passively.
            let session_b = pb.get(&b, a.addr()).await?;
            let mut selected = pa.paired_slot(b.id())?.state.subscribe();
            let session_a = selected
                .wait_for(|s| s.live().is_some())
                .await?
                .live()
                .unwrap();
            assert_eq!(session_a.token, session_b.token);
            assert_eq!(pa.phase(b.id()), ConnectionPhase::Connected);
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        b.close().await;
        announce.await?;
        Ok(())
    }

    #[tokio::test]
    async fn stream_priorities_keep_probes_and_terminals_ahead_of_forwarding() -> Result<()> {
        use paxri_core::session::StreamPriority as _;

        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, _) = pool(&a, &b);
        let (pb, mut at_b, _) = pool(&b, &a);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();
        timeout(Duration::from_secs(10), async {
            let session = pa.get(&a, b.addr()).await?;

            let probe = session.open(StreamRequest::ServiceProbe).await?;
            let terminal = session.open(StreamKind::ManagedTerminal).await?;
            let forward = session.open(StreamKind::Services).await?;
            let file = session.open(StreamKind::Files).await?;

            assert_eq!(probe.io.writer().priority()?, priority::CONTROL);
            assert_eq!(terminal.io.writer().priority()?, 1);
            assert_eq!(forward.io.writer().priority()?, 0);
            assert_eq!(file.io.writer().priority()?, -1);

            // Incoming Services streams start at control priority for DeviceInfo replies
            // and can be demoted to 0 before forwarding TCP/UDP traffic.
            let mut saw_services = false;
            let mut saw_terminal = false;
            for _ in 0..4 {
                let incoming = at_b.recv().await.context("missing incoming stream")?;
                match incoming.kind {
                    StreamKind::Services => {
                        assert_eq!(incoming.stream.io.writer().priority()?, priority::CONTROL);
                        incoming.stream.set_priority(0);
                        assert_eq!(incoming.stream.io.writer().priority()?, 0);
                        saw_services = true;
                    }
                    StreamKind::ManagedTerminal => {
                        assert_eq!(incoming.stream.io.writer().priority()?, 1);
                        saw_terminal = true;
                    }
                    StreamKind::Files => {
                        assert_eq!(incoming.stream.io.writer().priority()?, -1);
                    }
                    _ => {}
                }
            }
            assert!(saw_services && saw_terminal);
            drop((probe, terminal, forward, file));
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    async fn bulk_test_endpoint(ip: std::net::IpAddr) -> Result<Endpoint> {
        Ok(Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((ip, 0))?
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled)
            .bind()
            .await?)
    }

    async fn install_distinct_test_auxiliary(
        sa: &NativeSession,
        sb: &NativeSession,
    ) -> Result<(Endpoint, Endpoint)> {
        use std::net::{IpAddr, Ipv6Addr};
        let alt_ip = match bulk_test_endpoint(IpAddr::V6(Ipv6Addr::LOCALHOST)).await {
            Ok(ep) => {
                ep.close().await;
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            }
            Err(_) => IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
        };
        let a = bulk_test_endpoint(alt_ip).await?;
        let b = bulk_test_endpoint(alt_ip).await?;
        b.set_alpns(vec![BULK_PROTOCOL.to_vec()]);
        let (outgoing, incoming) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(a.connect(b.addr(), BULK_PROTOCOL).await?) },
            async { Ok::<_, anyhow::Error>(b.accept().await.context("aux closed")?.await?) },
        )?;
        let address_a = incoming.paths().iter().find(|p| p.is_selected())
            .context("auxiliary responder path")?.remote_addr().clone();
        let address_b = outgoing.paths().iter().find(|p| p.is_selected())
            .context("auxiliary initiator path")?.remote_addr().clone();
        // Make the bidi stream visible, then consume its handshake ACK before
        // handing both halves to the production feedback reader and writer.
        let (control_a, control_b) = tokio::try_join!(
            async {
                let (mut tx, mut rx) = outgoing.open_bi().await?;
                let _ = tx.set_priority(priority::CONTROL);
                tx.write_u8(0).await?;
                anyhow::ensure!(rx.read_u8().await? == 1, "test control acknowledgement");
                Ok::<_, anyhow::Error>((tx, rx))
            },
            async {
                let (mut tx, mut rx) = incoming.accept_bi().await?;
                let _ = tx.set_priority(priority::CONTROL);
                anyhow::ensure!(rx.read_u8().await? == 0, "test control request");
                tx.write_u8(1).await?;
                Ok::<_, anyhow::Error>((tx, rx))
            },
        )?;
        sb.install_test_auxiliary(incoming, address_a, control_b)?;
        sa.install_test_auxiliary(outgoing, address_b, control_a)?;
        sa.wait_for_test_peer_report().await?;
        Ok((a, b))
    }

    #[tokio::test]
    async fn auxiliary_download_uses_fresh_peer_tx_pressure_and_clears_with_report() -> Result<()> {
        use paxri_core::session::FileDirection;
        use std::net::IpAddr;
        let a = bulk_test_endpoint(IpAddr::V4(Ipv4Addr::LOCALHOST)).await?;
        let b = bulk_test_endpoint(IpAddr::V4(Ipv4Addr::LOCALHOST)).await?;
        // The primary monitor is disabled here so only the explicit local sender
        // observation changes; feedback and both data paths still use real QUIC.
        let (pa, _at_a, _) = pool(&a, &b);
        let (pb, mut at_b, _) = pool(&b, &a);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();

        timeout(Duration::from_secs(12), async {
            let sa = pa.get(&a, b.addr()).await?;
            let sb = pb.get(&b, a.addr()).await?;
            sa.set_test_primary_pressure(false, false);
            sb.set_test_primary_pressure(true, false);
            let (aux_a, aux_b) =
                install_distinct_test_auxiliary(&sa, &sb).await?;

            timeout(Duration::from_secs(3), async {
                while sa.test_peer_primary_pressure() != (false, true) {
                    tokio::task::yield_now().await;
                }
            }).await.context("peer TX pressure did not reach the download receiver")?;

            let mut download = sa.open(StreamRequest::File {
                direction: FileDirection::Download,
            }).await?;
            assert!(download.bulk.is_some(), "peer TX pressure must permit an auxiliary download");
            let mut sender = at_b.recv().await.context("missing auxiliary download request")?;
            assert!(sender.stream.bulk.is_some());
            let expected = b"download-via-peer-tx";
            sender.stream.write_all(expected).await?;
            let mut payload = vec![0; expected.len()];
            download.read_exact(&mut payload).await?;
            assert_eq!(&payload, expected);

            sb.set_test_primary_pressure(false, false);
            // This bound is shorter than the two-second report expiry, so success
            // requires the peer's explicit cleared report, not stale-state fallback.
            timeout(Duration::from_millis(1500), async {
                while sa.test_peer_primary_pressure() != (false, false) {
                    tokio::task::yield_now().await;
                }
            }).await.context("cleared peer pressure did not reach the download receiver")?;
            assert_eq!(
                sb.test_peer_primary_pressure(), (false, false),
                "receiver must report its own observations, without echoing peer TX pressure"
            );

            let mut recovered = sa.open(StreamRequest::File {
                direction: FileDirection::Download,
            }).await?;
            assert!(recovered.bulk.is_none(), "new downloads return to the recovered primary");
            let mut primary_sender = at_b.recv().await.context("missing primary download request")?;
            assert!(primary_sender.stream.bulk.is_none());
            let expected = b"download-via-primary";
            primary_sender.stream.write_all(expected).await?;
            let mut payload = vec![0; expected.len()];
            recovered.read_exact(&mut payload).await?;
            assert_eq!(&payload, expected);

            // Recovered primary pressure changes only new stream placement.
            sender.stream.write_all(b"still-open").await?;
            let mut remaining = [0; 10];
            download.read_exact(&mut remaining).await?;
            assert_eq!(&remaining, b"still-open");
            drop((download, sender, recovered, primary_sender));
            aux_a.close().await;
            aux_b.close().await;
            Ok::<_, anyhow::Error>(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn auxiliary_routes_only_pressured_data_and_preserves_priorities() -> Result<()> {
        use paxri_core::session::FileDirection;
        use std::net::IpAddr;
        let a = bulk_test_endpoint(IpAddr::V4(Ipv4Addr::LOCALHOST)).await?;
        let b = bulk_test_endpoint(IpAddr::V4(Ipv4Addr::LOCALHOST)).await?;
        // Explicit feedback in this routing test avoids a racing primary monitor.
        let (pa, _at_a, _) = pool(&a, &b);
        let (pb, mut at_b, _) = pool(&b, &a);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();

        timeout(Duration::from_secs(12), async {
            let sa = pa.get(&a, b.addr()).await?;
            let sb = pb.get(&b, a.addr()).await?;
            let (aux_a, aux_b) = install_distinct_test_auxiliary(&sa, &sb).await?;

            sa.set_test_primary_pressure(false, false);
            for request in [
                StreamRequest::File { direction: FileDirection::Upload },
                StreamRequest::File { direction: FileDirection::Download },
                StreamRequest::Kind(StreamKind::ForwardedTcp),
            ] {
                let stream = sa.open(request).await?;
                assert!(stream.bulk.is_none(), "idle primary must keep ordinary data");
                let received = at_b.recv().await.context("missing primary data")?;
                assert!(received.stream.bulk.is_none());
            }

            sa.set_test_primary_pressure(true, true);
            for request in [
                StreamRequest::ServiceProbe,
                StreamRequest::Kind(StreamKind::ManagedTerminal),
                StreamRequest::Kind(StreamKind::Command),
                StreamRequest::Kind(StreamKind::ForwardRules),
            ] {
                let mut stream = sa.open(request).await?;
                assert!(stream.bulk.is_none(), "high-priority traffic stays on primary under load");
                stream.write_u8(11).await?;
                let mut received = at_b.recv().await.context("missing primary control stream")?;
                assert!(received.stream.bulk.is_none());
                assert_eq!(received.stream.read_u8().await?, 11);
            }

            let mut held = Vec::new();
            for (request, kind) in [
                (StreamRequest::Kind(StreamKind::Services), StreamKind::Services),
                (StreamRequest::Kind(StreamKind::ForwardedTcp), StreamKind::ForwardedTcp),
                (StreamRequest::Kind(StreamKind::ForwardedUdp), StreamKind::ForwardedUdp),
                (StreamRequest::Kind(StreamKind::Pipe), StreamKind::Pipe),
                (StreamRequest::File { direction: FileDirection::Upload }, StreamKind::Files),
                (StreamRequest::File { direction: FileDirection::Download }, StreamKind::Files),
            ] {
                sa.set_test_auxiliary_pressure(false, false);
                // Incoming admission must not apply the receiver's outgoing-load gate.
                sb.set_test_primary_pressure(false, false);
                sb.set_test_auxiliary_pressure(true, true);
                let mut stream = sa.open(request).await?;
                assert!(stream.bulk.is_some(), "{kind:?} uses available auxiliary capacity");
                stream.write_u8(22).await?;
                let mut received = at_b.recv().await.context("missing auxiliary data")?;
                assert_eq!(received.kind, kind);
                assert!(received.stream.bulk.is_some());
                assert_eq!(received.stream.read_u8().await?, 22);
                held.push((stream, received));
            }
            let statuses = sa.connection_statuses();
            assert_eq!(statuses.len(), 2);
            assert_eq!(statuses[1].protocol, "Auxiliary data connection");
            assert_eq!(statuses[1].streams.get(&StreamKind::Files), Some(&2));
            assert_eq!(statuses[1].streams.get(&StreamKind::Services), Some(&2));
            assert_eq!(statuses[1].streams.get(&StreamKind::ForwardedTcp), Some(&1));
            assert_eq!(statuses[1].streams.get(&StreamKind::Command), Some(&1));
            drop(held);

            sa.set_test_primary_pressure(false, false);
            let stream = sa.open(StreamKind::ForwardedTcp).await?;
            assert!(stream.bulk.is_none(), "offloading stops once primary pressure clears");
            let received = at_b.recv().await.context("missing recovered-primary stream")?;
            drop((stream, received));
            aux_a.close().await;
            aux_b.close().await;
            Ok::<_, anyhow::Error>(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn pool_with_bulk(
        local: &Endpoint,
        remote: &Endpoint,
        bulk_enabled: bool,
        aux_relay: Option<crate::gateway::aux_relay::AuxRelay>,
        multi_routes: crate::gateway::egress::Routes,
        allow_primary_bypass: bool,
        relay_status: watch::Receiver<Vec<paxri_core::connection::RelayNodeStatus>>,
    ) -> (
        Arc<Connections>,
        mpsc::Receiver<IncomingStream<NativeSession>>,
        watch::Sender<Arc<Config>>,
    ) {
        let config = paxri_config::parse(&format!(
            "version=1\n[peers.peer]\nendpoint_id=\"{}\"",
            remote.id()
        ))
        .unwrap();
        let (grants, config) = watch::channel(Arc::new(config));
        let (tx, rx) = mpsc::channel(8);
        let mut capabilities = paxri_config::DeviceCapabilities::default();
        capabilities.bulk_paths = bulk_enabled;
        (
            Arc::new(Connections::new(
                local.clone(),
                config,
                tx,
                mpsc::channel(8).0,
                DeviceInfo {
                    platform: paxri_config::DevicePlatform::Linux,
                    capabilities,
                    device_name: None,
                },
                None,
                None,
                aux_relay,
                multi_routes,
                allow_primary_bypass,
                relay_status,
                Default::default(),
                Default::default(),
            )),
            rx,
            grants,
        )
    }

    #[tokio::test]
    async fn auxiliary_directional_pressure_and_feedback_route_real_streams() -> Result<()> {
        use paxri_core::session::FileDirection;
        use std::net::IpAddr;
        let a = bulk_test_endpoint(IpAddr::V4(Ipv4Addr::LOCALHOST)).await?;
        let b = bulk_test_endpoint(IpAddr::V4(Ipv4Addr::LOCALHOST)).await?;
        let (pa, _at_a, _) = pool(&a, &b);
        let (pb, mut at_b, _) = pool(&b, &a);
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();

        timeout(Duration::from_secs(12), async {
            let sa = pa.get(&a, b.addr()).await?;
            let sb = pb.get(&b, a.addr()).await?;
            let (aux_a, aux_b) = install_distinct_test_auxiliary(&sa, &sb).await?;

            for (tx, rx, upload, download, forward) in [
                (false, false, false, false, false),
                (true, false, true, false, true),
                (false, true, false, true, true),
                (true, true, true, true, true),
            ] {
                sa.set_test_primary_pressure(tx, rx);
                for (request, expected_aux) in [
                    (StreamRequest::File { direction: FileDirection::Upload }, upload),
                    (StreamRequest::File { direction: FileDirection::Download }, download),
                    (StreamRequest::Kind(StreamKind::ForwardedTcp), forward),
                ] {
                    sa.set_test_auxiliary_pressure(false, false);
                    let stream = sa.open(request).await?;
                    assert_eq!(stream.bulk.is_some(), expected_aux, "primary tx={tx}, rx={rx}");
                    let received = at_b.recv().await.context("missing directional stream")?;
                    assert_eq!(received.stream.bulk.is_some(), expected_aux);
                    drop((stream, received));
                }
            }

            // Real traffic is already using the auxiliary when fresh TX pressure arrives.
            sa.set_test_primary_pressure(true, true);
            sa.set_test_auxiliary_pressure(false, false);
            let running = sa.open(StreamRequest::File { direction: FileDirection::Upload }).await?;
            assert!(running.bulk.is_some());
            let running_peer = at_b.recv().await.context("missing initial auxiliary stream")?;
            for (request, expected_aux) in [
                (StreamRequest::File { direction: FileDirection::Upload }, false),
                (StreamRequest::File { direction: FileDirection::Download }, true),
                (StreamRequest::Kind(StreamKind::ForwardedTcp), false),
            ] {
                sa.set_test_auxiliary_pressure(true, false);
                let stream = sa.open(request).await?;
                assert_eq!(stream.bulk.is_some(), expected_aux, "auxiliary TX pressure gate");
                let received = at_b.recv().await.context("missing capacity-gated stream")?;
                assert_eq!(received.stream.bulk.is_some(), expected_aux);
                drop((stream, received));
            }
            drop((running, running_peer));
            aux_a.close().await;
            aux_b.close().await;
            Ok::<_, anyhow::Error>(())
        }).await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn auxiliary_disabled_attaches_no_meters_and_rejects_bulk_and_delegate() -> Result<()> {
        use bulk::{TestDelegateReject, TestTriggerDirection};

        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, _) = pool_with_bulk(
            &a,
            &b,
            false,
            None,
            Default::default(),
            false,
            watch::channel(Vec::new()).1,
        );
        let (pb, mut at_b, _) = pool_with_bulk(
            &b,
            &a,
            false,
            None,
            Default::default(),
            false,
            watch::channel(Vec::new()).1,
        );
        // Mirror gateway.rs: when allow_multi_interface is false, auxiliary ALPN is not registered.
        let ra = Router::builder(a.clone()).accept(PROTOCOL, pa.clone()).spawn();
        let rb = Router::builder(b.clone()).accept(PROTOCOL, pb.clone()).spawn();

        timeout(Duration::from_secs(10), async {
            let sa = pa.get(&a, b.addr()).await?;
            // Primary streams must have zero meter overhead when multi-interface is disabled.
            let mut s = sa.open(StreamKind::Files).await?;
            assert!(s.meter.is_none(), "disabled bulk must not attach StreamMeter");
            s.write_u8(42).await?;
            let mut inc = at_b.recv().await.context("missing incoming file stream")?;
            assert!(inc.stream.meter.is_none(), "disabled bulk must not meter accepted streams");
            assert_eq!(inc.stream.read_u8().await?, 42);
            drop((s, inc));

            // 0xf2 delegation cleanly returns Disabled in 1 RTT.
            let reply = sa
                .send_test_delegate(TestTriggerDirection::Tx, 512 * 1024)
                .await?;
            assert!(!reply.accepted);
            assert_eq!(reply.reason, Some(TestDelegateReject::Disabled));

            // Unregistered bulk ALPN is rejected at the transport boundary.
            assert!(a.connect(b.addr(), BULK_PROTOCOL).await.is_err());
            Ok::<_, anyhow::Error>(())
        })
        .await??;

        ra.shutdown().await?;
        rb.shutdown().await?;
        Ok(())
    }

    #[tokio::test]
    async fn single_nic_delegation_declines_without_extra_connection_and_multihomed_accepts()
    -> Result<()> {
        use bulk::{TestDelegateReject, TestTriggerDirection};
        use crate::gateway::egress::{Network, NetworkTransport, Routes};

        let one_nic = |ip: &str| {
            Routes::with_networks(vec![Network {
                id: 1,
                addresses: vec![ip.parse().unwrap()],
                dns: vec![],
                transport: NetworkTransport::Ethernet,
                default: true,
            }])
        };
        let two_nics = Routes::with_networks(vec![
            Network {
                id: 1,
                addresses: vec!["192.0.2.10".parse().unwrap()],
                dns: vec![],
                transport: NetworkTransport::Wifi,
                default: true,
            },
            Network {
                id: 2,
                addresses: vec!["198.51.100.20".parse().unwrap()],
                dns: vec![],
                transport: NetworkTransport::Cellular,
                default: false,
            },
        ]);

        // Case 1: 1-NIC <-> 1-NIC declines delegation in 1 RTT with zero auxiliary connections.
        let a = endpoint().await?;
        let b = endpoint().await?;
        let (pa, _at_a, _) = pool_with_bulk(
            &a,
            &b,
            true,
            None,
            one_nic("192.0.2.1"),
            false,
            watch::channel(Vec::new()).1,
        );
        let b_routes = one_nic("192.0.2.2");
        let (pb, _at_b, _) = pool_with_bulk(
            &b,
            &a,
            true,
            None,
            b_routes.clone(),
            false,
            watch::channel(Vec::new()).1,
        );
        let ra = Router::builder(a.clone())
            .accept(PROTOCOL, pa.clone())
            .accept(BULK_PROTOCOL, pa.clone())
            .spawn();
        let rb = Router::builder(b.clone())
            .accept(PROTOCOL, pb.clone())
            .accept(BULK_PROTOCOL, pb.clone())
            .spawn();

        timeout(Duration::from_secs(10), async {
            let sa = pa.get(&a, b.addr()).await?;
            let reply = sa
                .send_test_delegate(TestTriggerDirection::Rx, 400 * 1024)
                .await?;
            assert!(!reply.accepted);
            assert_eq!(reply.reason, Some(TestDelegateReject::NoSecondaryInterface));
            assert_eq!(sa.connection_statuses().len(), 1);
            #[cfg(not(target_os = "android"))]
            {
                let mut peer_topology = sa.bulk.telemetry.peer_topology.subscribe();
                peer_topology.wait_for(|r| r.is_some_and(|r| !r.secondary_possible)).await?;
                assert!(!sa.bulk.can_monitor(), "both single-interface peers should sleep");
                let first_id = sa.id();
                let primary = b_routes.candidates()[0].network.clone();
                b_routes.replace(vec![primary.clone(), Network {
                    id: 2,
                    addresses: vec!["198.51.100.2".parse().unwrap()],
                    dns: vec![],
                    transport: NetworkTransport::Ethernet,
                    default: false,
                }]);
                peer_topology.wait_for(|r| r.is_some_and(|r| r.secondary_possible)).await?;
                assert!(sa.bulk.can_monitor(), "remote topology report wakes the load monitor");
                assert_eq!(pa.live(b.id()).unwrap().id(), first_id);
                b_routes.replace(vec![primary]);
                peer_topology.wait_for(|r| r.is_some_and(|r| !r.secondary_possible)).await?;
                assert!(!sa.bulk.can_monitor());
                assert_eq!(sa.connection_statuses().len(), 1);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        rb.shutdown().await?;

        // Case 2: 1-NIC -> 2-NIC accepts delegation immediately.
        let c = endpoint().await?;
        let d = endpoint().await?;
        let (pc, _at_c, _) = pool_with_bulk(
            &c,
            &d,
            true,
            None,
            one_nic("192.0.2.3"),
            false,
            watch::channel(Vec::new()).1,
        );
        let (pd, _at_d, _) = pool_with_bulk(
            &d,
            &c,
            true,
            None,
            two_nics,
            false,
            watch::channel(Vec::new()).1,
        );
        let rc = Router::builder(c.clone())
            .accept(PROTOCOL, pc.clone())
            .accept(BULK_PROTOCOL, pc.clone())
            .spawn();
        let rd = Router::builder(d.clone())
            .accept(PROTOCOL, pd.clone())
            .accept(BULK_PROTOCOL, pd.clone())
            .spawn();

        timeout(Duration::from_secs(10), async {
            let sc = pc.get(&c, d.addr()).await?;
            let reply = sc
                .send_test_delegate(TestTriggerDirection::Rx, 400 * 1024)
                .await?;
            assert!(reply.accepted, "multihomed peer must accept delegation: {reply:?}");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        rc.shutdown().await?;
        rd.shutdown().await?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn auxiliary_negotiates_aux_relay_without_synthetic_bulk_traffic() -> Result<()> {
        use bulk::TestTriggerDirection;
        use crate::gateway::aux_relay::AuxRelay;
        use crate::gateway::egress::{Network, NetworkTransport, Routes};
        use iroh::RelayUrl;
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use paxri_core::connection::RelayNodeStatus;

        let lo_if: u64 = std::fs::read_to_string("/sys/class/net/lo/ifindex")?
            .trim()
            .parse()?;

        let mut cfg = ServerConfig::default();
        cfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(cfg).await?;
        let relay_url: RelayUrl = format!("http://{}", server.http_addr().unwrap()).parse()?;
        let relay_status_row = vec![RelayNodeStatus {
            url: relay_url.clone().into(),
            connected: true,
            checked_at_ms: Some(unix_time_ms()),
            rtt_ms: Some(1),
            routes: None,
        }];

        // Full paxri/bulk/1 AuxRelay negotiation between a 1-NIC peer (a) and a 2-NIC peer (b)
        // over the same relay URL, with b binding AuxRelay to its secondary NIC (lo).
        let aux_a = AuxRelay::new();
        let aux_b = AuxRelay::new();
        let a = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .relay_mode(RelayMode::custom([relay_url.clone()]))
            .portmapper_config(PortmapperConfig::Disabled)
            .add_custom_transport(Arc::new(aux_a.clone()))
            .bind()
            .await?;
        let b = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .relay_mode(RelayMode::custom([relay_url.clone()]))
            .portmapper_config(PortmapperConfig::Disabled)
            .add_custom_transport(Arc::new(aux_b.clone()))
            .bind()
            .await?;
        timeout(Duration::from_secs(8), async { tokio::join!(a.online(), b.online()) }).await?;

        let routes_a = Routes::with_networks(vec![Network {
            id: 9001,
            addresses: vec!["192.0.2.1".parse().unwrap()],
            dns: vec![],
            transport: NetworkTransport::Ethernet,
            default: true,
        }]);
        let routes_b = Routes::with_networks(vec![
            Network {
                id: 9002,
                addresses: vec!["192.0.2.2".parse().unwrap()],
                dns: vec![],
                transport: NetworkTransport::Wifi,
                default: true,
            },
            Network {
                id: lo_if,
                addresses: vec!["127.0.0.1".parse().unwrap()],
                dns: vec![],
                transport: NetworkTransport::Cellular,
                default: false,
            },
        ]);

        let (pa, mut at_a, _) = pool_with_bulk(
            &a,
            &b,
            true,
            Some(aux_a),
            routes_a,
            false,
            watch::channel(relay_status_row.clone()).1,
        );
        let (pb, _at_b, _) = pool_with_bulk(
            &b,
            &a,
            true,
            Some(aux_b),
            routes_b,
            false,
            watch::channel(relay_status_row).1,
        );
        let ra = Router::builder(a.clone())
            .accept(PROTOCOL, pa.clone())
            .accept(BULK_PROTOCOL, pa.clone())
            .spawn();
        let rb = Router::builder(b.clone())
            .accept(PROTOCOL, pb.clone())
            .accept(BULK_PROTOCOL, pb.clone())
            .spawn();

        timeout(Duration::from_secs(20), async {
            let sa = pa.get(&a, b.addr()).await?;
            let sb = pb.get(&b, a.addr()).await?;

            // The observed primary load triggers setup; setup itself must send only control
            // frames, including when no reverse-direction throughput was observed.
            sb.trigger_test_bulk_prepare(
                TestTriggerDirection::Tx,
                Some(256 * 1024),
                None,
            )
            .await?;

            let statuses_b = sb.connection_statuses();
            assert_eq!(statuses_b.len(), 2, "multihomed peer must install AuxRelay link");
            assert_eq!(statuses_b[1].path, PathKind::Relay);
            let statuses_a = sa.connection_statuses();
            assert_eq!(statuses_a.len(), 2, "1-NIC responder must install AuxRelay link");
            assert_eq!(statuses_b[1].protocol, "Auxiliary data connection");
            for status in statuses_a.iter().chain(&statuses_b) {
                let traffic = status.traffic.expect("QUIC traffic counters");
                assert!(
                    traffic.sent_bytes + traffic.received_bytes < 64 * 1024,
                    "setup must not generate throughput-test payloads: {:?}",
                    traffic
                );
                assert!(status.streams.is_empty(), "setup creates no business streams");
            }

            // End-to-end file stream now routes over the AuxRelay connection.
            sb.set_test_primary_pressure(true, true);
            let mut s = sb
                .open(StreamRequest::File {
                    direction: paxri_core::session::FileDirection::Upload,
                })
                .await?;
            assert!(s.bulk.is_some(), "file upload must ride the negotiated AuxRelay link");
            s.write_all(b"aux-relay-ok").await?;
            let mut inc = at_a.recv().await.context("missing AuxRelay stream")?;
            assert!(inc.stream.bulk.is_some());
            let mut buf = [0u8; 12];
            inc.stream.read_exact(&mut buf).await?;
            assert_eq!(&buf, b"aux-relay-ok");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        ra.shutdown().await?;
        rb.shutdown().await?;
        server.shutdown().await?;
        Ok(())
    }
}
