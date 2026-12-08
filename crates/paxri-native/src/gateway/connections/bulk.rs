//! One optional auxiliary data connection per primary admission (`paxri/bulk/1`).
//!
//! A passive monitor tracks primary-connection load, high-bandwidth stream share,
//! and QUIC send-bottleneck signals. Only when all three stay active and a distinct
//! physical path exists (including secondary local network interfaces on desktop and
//! on-demand cellular alongside Wi-Fi on Android) does the gateway open and measure
//! an alternate route in the background—never blocking stream creation and never
//! opening a competing same-path link.
pub(super) mod monitor;
mod probe;

use super::{Connections, NativeSession, NativeStream, status_stream_kind};
use crate::CONNECT_TIMEOUT;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, LocalTransportAddr, PathId, RecvStream, SendStream},
};
use monitor::{
    MONITOR_INTERVAL, PathSnapshot, PressureTracker, TrafficTracker, TriggerDirection,
    TriggerSignal, bytes_per_sec, evaluate_window,
};
pub(super) use monitor::StreamMeter;
use paxri_core::{
    StreamKind,
    connection::{PeerConnection, unix_time_ms},
    session::{FileDirection, IncomingStream},
};
use probe::{
    Baseline, DirectionRole, sample_client_directional, sample_server, sample_server_directional,
    veto_shared_bottleneck,
};
#[cfg(test)]
pub(super) use probe::DirectionRole as TestDirectionRole;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Mutex as AsyncMutex, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{Instant, timeout},
};

pub(in crate::gateway) const PROTOCOL: &[u8] = b"paxri/bulk/1";
pub(super) const PROBE: u8 = 0xf0;
const PRIMARY_UP: u8 = 1;
const PRIMARY_DOWN: u8 = 2;
const PRIMARY_BOTH: u8 = PRIMARY_UP | PRIMARY_DOWN;
#[cfg(target_os = "android")]
const SETUP: Duration = Duration::from_secs(11);
#[cfg(not(target_os = "android"))]
const SETUP: Duration = Duration::from_secs(8);
const VALIDATE: Duration = Duration::from_millis(1200);
const COOLDOWN: Duration = Duration::from_secs(60);
const RETIRE_COOLDOWN: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(30);
const SCORE_LIFETIME: Duration = Duration::from_secs(120);
const LINK_LABEL: &str = "Auxiliary data connection";

#[cfg(target_os = "android")]
type SecondaryLease = Option<crate::gateway::egress::android::SecondaryInterfaceLease>;
#[cfg(not(target_os = "android"))]
type SecondaryLease = ();

#[derive(Clone, Debug, PartialEq, Eq)]
enum PathIdentity {
    /// Direct UDP path identified by optional local source IP and remote peer IP.
    Direct { local: Option<IpAddr>, remote: IpAddr },
    /// Relay, TURN, or other non-direct transport.
    Other(TransportAddr),
}

fn os_local_ip_for(remote: SocketAddr) -> Option<IpAddr> {
    let bind = if remote.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = std::net::UdpSocket::bind(bind).ok()?;
    socket.connect(remote).ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

fn path_identity(
    direct: Option<&crate::gateway::direct::DirectUdp>,
    remote: &TransportAddr,
    local: Option<&LocalTransportAddr>,
) -> PathIdentity {
    match remote {
        TransportAddr::Ip(sock) => {
            let local_ip = local
                .and_then(|l| match l {
                    LocalTransportAddr::Ip(ip) => *ip,
                    _ => None,
                })
                .or_else(|| os_local_ip_for(*sock));
            PathIdentity::Direct {
                local: local_ip,
                remote: sock.ip(),
            }
        }
        TransportAddr::Custom(addr) if addr.id() == crate::gateway::direct::ID => {
            match crate::gateway::direct::address(addr) {
                Some(sock) => PathIdentity::Direct {
                    local: direct.and_then(|d| d.local_ip(addr)),
                    remote: sock.ip(),
                },
                None => PathIdentity::Other(remote.clone()),
            }
        }
        _ => PathIdentity::Other(remote.clone()),
    }
}

fn distinct_paths(a: &PathIdentity, b: &PathIdentity) -> bool {
    match (a, b) {
        (
            PathIdentity::Direct {
                local: la,
                remote: ra,
            },
            PathIdentity::Direct {
                local: lb,
                remote: rb,
            },
        ) => ra != rb || (la.is_some() && lb.is_some() && la != lb),
        _ => a != b,
    }
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_link_local()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

fn same_private_subnet(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a.octets()[..3] == b.octets()[..3],
        (IpAddr::V6(a), IpAddr::V6(b)) => a.octets()[..8] == b.octets()[..8],
        _ => false,
    }
}

fn selected(
    direct: Option<&crate::gateway::direct::DirectUdp>,
    conn: &Connection,
) -> Option<(TransportAddr, PathIdentity)> {
    conn.paths().iter().find(|p| p.is_selected()).map(|p| {
        let remote = p.remote_addr().clone();
        let identity = path_identity(direct, &remote, Some(p.local_addr()));
        (remote, identity)
    })
}

#[derive(Debug)]
pub(super) struct Bulk {
    endpoint: Endpoint,
    incoming: mpsc::Sender<IncomingStream<NativeSession>>,
    headers: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    turn: Option<crate::gateway::turn::Network>,
    direct: Option<crate::gateway::direct::DirectUdp>,
    supported: watch::Sender<Option<bool>>,
    outgoing: AsyncMutex<()>,
    inbound: Semaphore,
    baseline_mode: AtomicU8,
    primary_pressured: AtomicBool,
    traffic: TrafficTracker,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    link: Option<Arc<Link>>,
    attempted: Option<Instant>,
    retired_at: Option<Instant>,
    received_attempt: Option<Instant>,
    candidate: usize,
}

#[derive(Debug)]
struct Link {
    conn: Connection,
    address: TransportAddr,
    identity: PathIdentity,
    since: i64,
    measured_at: Instant,
    upload: DirectionRole,
    download: DirectionRole,
    usage: Mutex<Usage>,
    _secondary_lease: SecondaryLease,
}

#[derive(Debug)]
struct Usage {
    streams: BTreeMap<StreamKind, usize>,
    idle_since: Instant,
    draining: bool,
}

impl Usage {
    fn total(&self) -> usize {
        self.streams.values().sum()
    }
}

pub(super) struct Lease {
    link: Arc<Link>,
    kind: StreamKind,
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
    fn accepts(kind: StreamKind) -> bool {
        !super::is_low_latency_priority(super::stream_priority(kind))
    }

    fn role_for(&self, direction: Option<FileDirection>) -> DirectionRole {
        match direction {
            Some(FileDirection::Upload) => self.upload,
            Some(FileDirection::Download) => self.download,
            // Bidirectional data streams require both directions to qualify so asymmetric
            // alternate paths cannot degrade reverse-heavy TCP/UDP/pipe traffic.
            None => self.upload.min(self.download),
        }
    }

    fn lease(self: &Arc<Self>, kind: StreamKind) -> Option<Lease> {
        let mut usage = self.usage.lock().expect("bulk stream count");
        if usage.draining || self.conn.close_reason().is_some() {
            return None;
        }
        let category = status_stream_kind(kind);
        *usage.streams.entry(category).or_default() += 1;
        Some(Lease {
            link: self.clone(),
            kind: category,
        })
    }

    fn retire_if_idle(&self, primary_converged: bool) -> bool {
        let mut usage = self.usage.lock().expect("bulk stream count");
        if usage.total() == 0
            && (primary_converged
                || usage.idle_since.elapsed() >= IDLE
                || self.measured_at.elapsed() >= SCORE_LIFETIME)
        {
            usage.draining = true;
            return true;
        }
        false
    }
}

// Requests can be cancelled while opening, validating or sampling a candidate.
struct Candidate(Option<Connection>);
impl Drop for Candidate {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            conn.close(0u32.into(), b"unused auxiliary path");
        }
    }
}

struct BaselineReset<'a>(&'a AtomicU8);
impl Drop for BaselineReset<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

impl Bulk {
    pub(super) fn new(
        endpoint: Endpoint,
        incoming: mpsc::Sender<IncomingStream<NativeSession>>,
        headers: Arc<Semaphore>,
        budget: Arc<Semaphore>,
        turn: Option<crate::gateway::turn::Network>,
        direct: Option<crate::gateway::direct::DirectUdp>,
    ) -> Self {
        Self {
            endpoint,
            incoming,
            headers,
            budget,
            turn,
            direct,
            supported: watch::channel(None).0,
            outgoing: Default::default(),
            inbound: Semaphore::new(1),
            baseline_mode: AtomicU8::new(0),
            primary_pressured: AtomicBool::new(false),
            traffic: TrafficTracker::default(),
            state: Default::default(),
        }
    }

    pub(super) fn set_supported(&self, supported: bool) {
        self.supported.send_replace(Some(supported));
    }

    fn is_supported(&self) -> bool {
        *self.supported.borrow() == Some(true)
    }

    pub(super) fn register_primary_stream(&self, priority: i32) -> Arc<StreamMeter> {
        self.traffic.register(priority)
    }

    pub(super) fn wake_monitor(&self) {
        self.traffic.wake();
    }

    pub(super) fn primary_pressured(&self) -> bool {
        self.primary_pressured.load(Ordering::Relaxed)
    }

    fn can_attempt(&self) -> bool {
        let state = self.state.lock().expect("bulk path");
        if state.attempted.is_some_and(|at| at.elapsed() < COOLDOWN) {
            return false;
        }
        if state
            .retired_at
            .is_some_and(|at| at.elapsed() < RETIRE_COOLDOWN)
        {
            return false;
        }
        true
    }

    fn live(&self) -> Option<Arc<Link>> {
        self.state
            .lock()
            .expect("bulk path")
            .link
            .clone()
            .filter(|l| l.conn.close_reason().is_none())
    }

    pub(super) fn status(&self, primary: &NativeSession) -> Option<PeerConnection> {
        let link = self.live()?;
        let streams = link.usage.lock().expect("bulk stream count").streams.clone();
        Some(primary.physical_status(&link.conn, link.since, LINK_LABEL, streams))
    }

    async fn candidates(&self, primary: &Connection) -> Vec<TransportAddr> {
        let direct = self.direct.as_ref();
        let Some((current_addr, current_id)) = selected(direct, primary) else {
            return vec![];
        };
        let Some(info) = self.endpoint.remote_info(primary.remote_id()).await else {
            return vec![];
        };
        let paths = primary.paths();
        let loopback = matches!(
            current_id,
            PathIdentity::Direct { remote, .. } if remote.is_loopback()
        );
        let mut peer_ips = BTreeSet::new();
        if let TransportAddr::Ip(sock) = &current_addr {
            peer_ips.insert(*sock);
        } else if let TransportAddr::Custom(a) = &current_addr
            && let Some(sock) = crate::gateway::direct::address(a)
        {
            peer_ips.insert(sock);
        }

        let mut addrs: Vec<(TransportAddr, bool)> = Vec::new();
        let mut seen_direct: BTreeSet<(Option<IpAddr>, SocketAddr)> = BTreeSet::new();

        for remote in info.into_addrs().map(|info| info.into_addr()) {
            let valid = match &remote {
                TransportAddr::Ip(sock) => {
                    let ok = sock.port() != 0
                        && !sock.ip().is_unspecified()
                        && !sock.ip().is_multicast()
                        && (loopback || !sock.ip().is_loopback());
                    if ok {
                        peer_ips.insert(*sock);
                    }
                    ok
                }
                TransportAddr::Relay(_) => true,
                TransportAddr::Custom(a) if a.id() == crate::gateway::direct::ID => {
                    if let Some(sock) = crate::gateway::direct::address(a) {
                        peer_ips.insert(sock);
                    }
                    paths.iter().any(|p| p.remote_addr() == &remote)
                }
                TransportAddr::Custom(a) => self
                    .turn
                    .as_ref()
                    .is_some_and(|net| net.active(primary.remote_id(), a)),
                _ => false,
            };
            if !valid {
                continue;
            }
            let local = paths
                .iter()
                .find(|p| p.remote_addr() == &remote)
                .map(|p| p.local_addr().clone());
            let cand_id = path_identity(direct, &remote, local.as_ref());
            if !distinct_paths(&current_id, &cand_id) {
                continue;
            }
            let cross_subnet_private = match (&remote, &cand_id) {
                (
                    TransportAddr::Custom(a),
                    PathIdentity::Direct {
                        local: Some(lip),
                        remote: rip,
                    },
                ) if a.id() == crate::gateway::direct::ID => {
                    if let Some(sock) = crate::gateway::direct::address(a)
                        && !seen_direct.insert((Some(*lip), sock))
                    {
                        continue;
                    }
                    is_private_ip(*rip) && !same_private_subnet(*lip, *rip)
                }
                (TransportAddr::Ip(sock), PathIdentity::Direct { local, .. }) => {
                    if !seen_direct.insert((*local, *sock)) {
                        continue;
                    }
                    false
                }
                _ => false,
            };
            addrs.push((remote, cross_subnet_private));
        }

        // Actively enumerate additional local physical NICs against known peer IP endpoints
        // (including single-IP peers reached over a different local interface such as
        // Ethernet + Wi-Fi on desktop or Wi-Fi + Cellular on Android).
        if let Some(direct) = direct {
            for peer_sock in peer_ips {
                for (local_ip, custom_addr) in direct.candidate_paths(peer_sock) {
                    let cand_id = PathIdentity::Direct {
                        local: Some(local_ip),
                        remote: peer_sock.ip(),
                    };
                    if !distinct_paths(&current_id, &cand_id) {
                        continue;
                    }
                    if !seen_direct.insert((Some(local_ip), peer_sock)) {
                        continue;
                    }
                    let cross_subnet_private =
                        is_private_ip(peer_sock.ip()) && !same_private_subnet(local_ip, peer_sock.ip());
                    addrs.push((custom_addr, cross_subnet_private));
                }
            }
        }

        // Try live validated paths first, then direct paths with matching scope/global peer IPs,
        // before spending validation budget on cross-subnet private hints or relays/TURN.
        addrs.sort_by_key(|(addr, cross_subnet_private)| {
            (
                !paths.iter().any(|p| p.remote_addr() == addr),
                crate::gateway::paths::kind(addr) != paxri_core::connection::PathKind::Direct,
                *cross_subnet_private,
                addr.clone(),
            )
        });
        addrs.into_iter().map(|(addr, _)| addr).collect()
    }
}

impl NativeSession {
    /// Non-blocking transparent routing onto an already-validated auxiliary link.
    /// High-priority streams never call this; callers fall back to primary on `None`.
    pub(super) async fn try_open_auxiliary(
        &self,
        kind: StreamKind,
        priority: i32,
        direction: Option<FileDirection>,
    ) -> Option<NativeStream> {
        let link = self.bulk.live()?;
        if link.measured_at.elapsed() >= SCORE_LIFETIME || !Link::accepts(kind) {
            return None;
        }
        let role = link.role_for(direction);
        let eligible = match role {
            DirectionRole::Faster => true,
            DirectionRole::Overflow => self.bulk.primary_pressured(),
            DirectionRole::None => false,
        };
        if !eligible {
            return None;
        }
        let direct = self.bulk.direct.as_ref();
        let (aux_addr, _) = selected(direct, &link.conn)?;
        let (_, primary_id) = selected(direct, &self.conn)?;
        if aux_addr != link.address || !distinct_paths(&primary_id, &link.identity) {
            return None;
        }
        let lease = link.lease(kind)?;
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
            _ => None,
        }
    }

    /// Passive background monitor that observes primary-path load, high-bandwidth task share,
    /// and QUIC link bottlenecks, and brings up an auxiliary alternate path asynchronously.
    pub(super) fn spawn_bulk_monitor(&self) {
        let session = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = session.conn.closed() => return,
                    _ = session.bulk.incoming.closed() => return,
                    _ = session.bulk.traffic.wait_for_eligible() => {}
                }
                let mut prev_path = PathSnapshot::from_connection(&session.conn);
                let mut last_tick = Instant::now();
                let mut pressure = PressureTracker::default();
                let mut idle_ticks: u8 = 0;
                let mut interval = tokio::time::interval(MONITOR_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await; // consume immediate first tick

                loop {
                    tokio::select! {
                        _ = session.conn.closed() => return,
                        _ = session.bulk.incoming.closed() => return,
                        _ = interval.tick() => {}
                    }
                    let now = Instant::now();
                    let elapsed = now.saturating_duration_since(last_tick);
                    last_tick = now;

                    let streams = session.bulk.traffic.sample(elapsed);
                    let cur_path = PathSnapshot::from_connection(&session.conn);

                    if let (Some(prev), Some(cur)) = (prev_path, cur_path) {
                        let assessment = evaluate_window(&prev, &cur, streams, elapsed);
                        session
                            .bulk
                            .primary_pressured
                            .store(assessment.pressured, Ordering::Relaxed);
                        let allow_rx_fallback = session.bulk.direct.is_some();
                        if let Some(trigger) = pressure.observe(
                            assessment,
                            streams.interactive_active,
                            allow_rx_fallback,
                        )
                            && session.bulk.live().is_none()
                            && session.bulk.is_supported()
                            && session.bulk.can_attempt()
                        {
                            let session = session.clone();
                            tokio::spawn(async move {
                                let Ok(_guard) = session.bulk.outgoing.try_lock() else {
                                    return;
                                };
                                if session.bulk.live().is_some() {
                                    return;
                                }
                                let setup = timeout(SETUP, async {
                                    tokio::select! {
                                        _ = session.conn.closed() => anyhow::bail!("primary closed"),
                                        result = session.prepare_auxiliary(trigger) => result,
                                    }
                                })
                                .await;
                                if !matches!(setup, Ok(Ok(()))) {
                                    log::debug!("auxiliary path preparation: {setup:?}");
                                }
                            });
                        }
                    } else {
                        session
                            .bulk
                            .primary_pressured
                            .store(false, Ordering::Relaxed);
                        pressure.reset();
                    }
                    prev_path = cur_path;

                    if !streams.has_eligible_open && streams.total_tx == 0 && streams.total_rx == 0
                    {
                        idle_ticks = idle_ticks.saturating_add(1);
                        if idle_ticks >= 2 {
                            session
                                .bulk
                                .primary_pressured
                                .store(false, Ordering::Relaxed);
                            break;
                        }
                    } else {
                        idle_ticks = 0;
                    }
                }
            }
        });
    }

    async fn prepare_auxiliary(&self, trigger: TriggerSignal) -> Result<()> {
        if !self.bulk.is_supported() {
            return Ok(());
        }
        #[cfg(target_os = "android")]
        let secondary_lease: SecondaryLease = {
            let lease = crate::gateway::egress::android::acquire_secondary_interface();
            if let Some(direct) = &self.bulk.direct
                && direct.interface_count() < 2
            {
                let mut changes = crate::gateway::egress::android::changes();
                let _ = timeout(
                    Duration::from_secs(3),
                    changes.wait_for(|nets| nets.len() >= 2),
                )
                .await;
                direct.refresh_routes().await;
            }
            Some(lease)
        };
        #[cfg(not(target_os = "android"))]
        let secondary_lease: SecondaryLease = ();

        let candidates = self.bulk.candidates(&self.conn).await;
        if candidates.is_empty() {
            return Ok(());
        }
        let _budget = self.bulk.budget.try_acquire()?;
        let start = {
            let mut state = self.bulk.state.lock().expect("bulk path");
            if state.attempted.is_some_and(|at| at.elapsed() < COOLDOWN)
                || state
                    .retired_at
                    .is_some_and(|at| at.elapsed() < RETIRE_COOLDOWN)
            {
                return Ok(());
            }
            state.attempted = Some(Instant::now());
            let start = state.candidate % candidates.len();
            state.candidate = start + 1;
            start
        };

        let peer = self.conn.remote_id();
        let conn = self.bulk.endpoint.connect(peer, PROTOCOL).await?;
        let mut candidate = Candidate(Some(conn.clone()));
        let (mut tx, mut rx) = conn.open_bi().await?;
        // Never inject probe traffic into an already-saturated primary direction.
        // Sample only idle primary direction(s) so both upload and download have a baseline.
        let sample_mode = (if trigger.tx_goodput_bps.is_none() {
            PRIMARY_UP
        } else {
            0
        }) | (if trigger.rx_goodput_bps.is_none() {
            PRIMARY_DOWN
        } else {
            0
        });
        tx.write_all(&self.token).await?;
        tx.write_u8(sample_mode).await?;
        anyhow::ensure!(rx.read_u8().await? == 1, "peer declined auxiliary path");

        let (id, addr, aux_identity) = self
            .select_candidate_path(&conn, &candidates, start)
            .await?;
        tx.write_u32(id).await?;
        anyhow::ensure!(rx.read_u8().await? == 1, "peer did not validate auxiliary path");

        let [primary_up_sample, primary_down_sample] = if sample_mode != 0 {
            let (mut base_tx, mut base_rx) = self.conn.open_bi().await?;
            base_tx.write_u8(PROBE).await?;
            sample_client_directional(
                &mut base_tx,
                &mut base_rx,
                self,
                trigger.interactive,
                sample_mode & PRIMARY_UP != 0,
                sample_mode & PRIMARY_DOWN != 0,
            )
            .await?
        } else {
            [None, None]
        };

        // Observe primary TX across the candidate upload sample so a shared underlying
        // bottleneck (e.g. IPv4+IPv6 on one NIC) cannot pass as an independent Overflow path.
        let primary_before_up = PathSnapshot::from_connection(&self.conn);
        let up_start = Instant::now();
        let [cand_up, _] = sample_client_directional(
            &mut tx,
            &mut rx,
            self,
            trigger.interactive,
            true,
            false,
        )
        .await?;
        let up_elapsed = up_start.elapsed();
        let primary_after_up = PathSnapshot::from_connection(&self.conn);
        let cand_up = cand_up.context("missing candidate upload sample")?;

        let primary_before_down = PathSnapshot::from_connection(&self.conn);
        let down_start = Instant::now();
        let [_, cand_down] = sample_client_directional(
            &mut tx,
            &mut rx,
            self,
            trigger.interactive,
            false,
            true,
        )
        .await?;
        let down_elapsed = down_start.elapsed();
        let primary_after_down = PathSnapshot::from_connection(&self.conn);
        let cand_down = cand_down.context("missing candidate download sample")?;

        let up_baseline = match (primary_up_sample, trigger.tx_goodput_bps) {
            (Some(sampled), _) => Baseline::Sampled(sampled),
            (None, Some(goodput_bps)) => Baseline::Observed {
                goodput_bps,
                primary_p95_us: None,
            },
            (None, None) => Baseline::Observed {
                goodput_bps: 0,
                primary_p95_us: None,
            },
        };
        let down_baseline = match (primary_down_sample, trigger.rx_goodput_bps) {
            (Some(sampled), _) => Baseline::Sampled(sampled),
            (None, Some(goodput_bps)) => Baseline::Observed {
                goodput_bps,
                primary_p95_us: None,
            },
            (None, None) => Baseline::Observed {
                goodput_bps: 0,
                primary_p95_us: None,
            },
        };
        let mut up = cand_up.classify(up_baseline);
        if let (Some(baseline_tx), Some(before), Some(after)) =
            (trigger.tx_goodput_bps, primary_before_up, primary_after_up)
            && before.path_id == after.path_id
            && up_elapsed >= Duration::from_millis(100)
        {
            let d_send_lim = after
                .cwnd_limited_events
                .saturating_sub(before.cwnd_limited_events)
                .saturating_add(
                    after
                        .pacing_limited_events
                        .saturating_sub(before.pacing_limited_events),
                );
            let d_app_lim = after
                .app_limited_events
                .saturating_sub(before.app_limited_events);
            let still_pressured = d_send_lim > 0
                && u128::from(d_send_lim) * 10
                    >= u128::from(d_send_lim.saturating_add(d_app_lim)) * 6;
            let primary_during_bps = bytes_per_sec(
                after.udp_tx_bytes.saturating_sub(before.udp_tx_bytes),
                up_elapsed,
            )
            .saturating_mul(95)
                / 100;
            up = veto_shared_bottleneck(
                up,
                baseline_tx,
                primary_during_bps,
                cand_up.min_goodput_bps(),
                still_pressured,
            );
        }
        let mut down = cand_down.classify(down_baseline);
        if let (Some(baseline_rx), Some(before), Some(after)) =
            (trigger.rx_goodput_bps, primary_before_down, primary_after_down)
            && before.path_id == after.path_id
            && down_elapsed >= Duration::from_millis(100)
        {
            let primary_during_bps = bytes_per_sec(
                after.udp_rx_bytes.saturating_sub(before.udp_rx_bytes),
                down_elapsed,
            )
            .saturating_mul(95)
                / 100;
            // Only veto RX overflow if primary still carried active receive traffic during the sample.
            let still_receiving = primary_during_bps >= monitor::MIN_LOAD_BYTES_PER_SEC / 2;
            down = veto_shared_bottleneck(
                down,
                baseline_rx,
                primary_during_bps,
                cand_down.min_goodput_bps(),
                still_receiving,
            );
        }
        log::debug!(
            "auxiliary path samples ({:?}), observed=({:?}, {:?}), candidate=({cand_up:?}, {cand_down:?}), roles=({up:?}, {down:?})",
            trigger.direction,
            trigger.tx_goodput_bps,
            trigger.rx_goodput_bps,
        );
        let qualified = match trigger.direction {
            TriggerDirection::Tx => up != DirectionRole::None,
            TriggerDirection::Rx => down != DirectionRole::None,
        };
        anyhow::ensure!(
            qualified,
            "alternate path offers no sustained gain for the bottlenecked direction"
        );
        let direct = self.bulk.direct.as_ref();
        anyhow::ensure!(
            selected(direct, &conn).is_some_and(|(a, _)| a == addr)
                && selected(direct, &self.conn)
                    .is_some_and(|(_, p)| distinct_paths(&p, &aux_identity)),
            "paths converged during measurement"
        );
        let flags = (up as u8) | ((down as u8) << 2);
        tx.write_u8(flags).await?;
        anyhow::ensure!(
            rx.read_u8().await? == 1,
            "peer did not accept measured auxiliary path"
        );
        self.install_bulk(conn, addr, aux_identity, up, down, secondary_lease)?;
        candidate.0.take();
        Ok(())
    }

    async fn select_candidate_path(
        &self,
        conn: &Connection,
        candidates: &[TransportAddr],
        start: usize,
    ) -> Result<(u32, TransportAddr, PathIdentity)> {
        let direct = self.bulk.direct.as_ref();
        for addr in candidates
            .iter()
            .cycle()
            .skip(start)
            .take(candidates.len().min(4))
        {
            if !self
                .bulk
                .endpoint
                .prefer_connection_path(conn, addr.clone())
                .await
            {
                continue;
            }
            let valid = async {
                let mut updates = std::pin::pin!(conn.paths_stream());
                while let Some(paths) = updates.next().await {
                    if let Some(path) = paths
                        .iter()
                        .find(|p| p.is_selected() && p.remote_addr() == addr)
                    {
                        let identity = path_identity(direct, addr, Some(path.local_addr()));
                        // noq exposes the numeric wire path ID through Display and From<u32>.
                        return Ok::<_, anyhow::Error>((
                            path.id().to_string().parse::<u32>()?,
                            identity,
                        ));
                    }
                }
                anyhow::bail!("auxiliary path closed");
            };
            if let Ok(Ok((id, identity))) = timeout(VALIDATE, valid).await {
                return Ok((id, addr.clone(), identity));
            }
        }
        anyhow::bail!("no validated alternate path")
    }

    pub(super) async fn serve_primary_probe(&self, mut tx: SendStream, mut rx: RecvStream) {
        // Only admit a bounded baseline sample during a live auxiliary handshake.
        if self.bulk.inbound.available_permits() != 0 {
            return;
        }
        let mode = self.bulk.baseline_mode.swap(0, Ordering::AcqRel);
        if mode == 0 {
            return;
        }
        let _ = timeout(
            SETUP,
            sample_server_directional(
                &mut tx,
                &mut rx,
                mode & PRIMARY_UP != 0,
                mode & PRIMARY_DOWN != 0,
            ),
        )
        .await;
    }

    fn install_bulk(
        &self,
        conn: Connection,
        address: TransportAddr,
        identity: PathIdentity,
        upload: DirectionRole,
        download: DirectionRole,
        secondary_lease: SecondaryLease,
    ) -> Result<()> {
        let link = Arc::new(Link {
            conn,
            address,
            identity,
            upload,
            download,
            since: unix_time_ms(),
            measured_at: Instant::now(),
            usage: Mutex::new(Usage {
                streams: BTreeMap::new(),
                idle_since: Instant::now(),
                draining: false,
            }),
            _secondary_lease: secondary_lease,
        });
        {
            let mut state = self.bulk.state.lock().expect("bulk path");
            anyhow::ensure!(
                self.conn.close_reason().is_none()
                    && state
                        .link
                        .as_ref()
                        .is_none_or(|old| old.conn.close_reason().is_some()),
                "auxiliary path already retired or occupied"
            );
            state.link = Some(link.clone());
            // Clear failure cooldown once a link succeeds so future reprobes wait only RETIRE_COOLDOWN.
            state.attempted = None;
            state.received_attempt = None;
            state.retired_at = None;
        }
        let log = self.journal.for_link(&link.conn, link.since);
        self.observe_routes(link.conn.clone(), log, LINK_LABEL);
        let session = self.clone();
        tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            let mut tick = tokio::time::interval(IDLE / 4);
            loop {
                tokio::select! {
                    _ = session.conn.closed() => break,
                    _ = session.bulk.incoming.closed() => break,
                    _ = tick.tick() => {
                        let converged = selected(session.bulk.direct.as_ref(), &session.conn)
                            .is_some_and(|(_, p)| !distinct_paths(&p, &link.identity));
                        if link.retire_if_idle(converged) {
                            break;
                        }
                    }
                    _ = tasks.join_next(), if !tasks.is_empty() => {},
                    stream = link.conn.accept_bi() => {
                        let Ok((mut tx, mut rx)) = stream else { break };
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
                                kind,
                                rx,
                                tx,
                                Some(lease),
                                super::stream_priority(kind),
                            );
                            let _ = session.bulk.incoming.send(IncomingStream {
                                session: session.clone(),
                                kind,
                                stream,
                            }).await;
                        });
                    }
                }
            }
            link.conn.close(0u32.into(), b"auxiliary path retired");
            let mut state = session.bulk.state.lock().expect("bulk path");
            if state
                .link
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &link))
            {
                state.link = None;
                state.retired_at = Some(Instant::now());
            }
        });
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn install_test_auxiliary(
        &self,
        conn: Connection,
        address: TransportAddr,
        upload: DirectionRole,
        download: DirectionRole,
    ) -> Result<()> {
        let identity = path_identity(self.bulk.direct.as_ref(), &address, None);
        #[cfg(target_os = "android")]
        let lease = None;
        #[cfg(not(target_os = "android"))]
        let lease = ();
        self.install_bulk(conn, address, identity, upload, download, lease)
    }

    #[cfg(test)]
    pub(super) fn set_test_primary_pressured(&self, pressured: bool) {
        self.bulk
            .primary_pressured
            .store(pressured, Ordering::Relaxed);
    }
}

impl Connections {
    pub(super) async fn accept_bulk(&self, conn: Connection) -> Result<()> {
        let mut candidate = Candidate(Some(conn.clone()));
        let peer = conn.remote_id();
        let session = self
            .paired_slot(peer)?
            .live()
            .context("missing primary session")?;
        let pool = &session.bulk;
        let _inbound = pool.inbound.try_acquire()?;
        let _budget = pool.budget.try_acquire()?;
        let _reset_baseline = BaselineReset(&pool.baseline_mode);
        let accept = async {
            pool.baseline_mode.store(0, Ordering::Release);
            let (mut tx, mut rx) = conn.accept_bi().await?;
            let mut token = [0; 16];
            rx.read_exact(&mut token).await?;
            let sample_mode = rx.read_u8().await?;
            anyhow::ensure!(
                token == session.token
                    && sample_mode <= PRIMARY_BOTH
                    && self.local_info.borrow().capabilities.bulk_paths,
                "auxiliary path is not bound to this admission"
            );
            anyhow::ensure!(pool.live().is_none(), "auxiliary connection already active");
            // In a simultaneous dial the smaller identity keeps its outgoing attempt.
            anyhow::ensure!(
                pool.endpoint.id() > peer || pool.outgoing.try_lock().is_ok(),
                "simultaneous auxiliary path"
            );
            {
                let mut state = pool.state.lock().expect("bulk path");
                anyhow::ensure!(
                    !state
                        .received_attempt
                        .is_some_and(|at| at.elapsed() < COOLDOWN)
                        && !state
                            .retired_at
                            .is_some_and(|at| at.elapsed() < RETIRE_COOLDOWN),
                    "auxiliary probe cooling down"
                );
                state.received_attempt = Some(Instant::now());
            }
            tx.write_u8(1).await?;
            let id = PathId::from(rx.read_u32().await?);
            let mut updates = std::pin::pin!(conn.paths_stream());
            let addr = loop {
                let paths = updates.next().await.context("auxiliary path closed")?;
                if let Some(path) = paths.iter().find(|path| path.id() == id) {
                    break path.remote_addr().clone();
                }
            };
            anyhow::ensure!(
                pool.endpoint
                    .prefer_connection_path(&conn, addr.clone())
                    .await
            );
            let direct = pool.direct.as_ref();
            let mut selected_updates = std::pin::pin!(conn.paths_stream());
            let aux_identity = loop {
                let paths = selected_updates
                    .next()
                    .await
                    .context("auxiliary path closed")?;
                if let Some(path) = paths.iter().find(|p| p.id() == id && p.is_selected()) {
                    break path_identity(direct, &addr, Some(path.local_addr()));
                }
            };
            anyhow::ensure!(
                selected(direct, &session.conn)
                    .is_some_and(|(_, p)| distinct_paths(&p, &aux_identity)),
                "auxiliary path matches primary"
            );
            pool.baseline_mode.store(sample_mode, Ordering::Release);
            tx.write_u8(1).await?;
            sample_server(&mut tx, &mut rx).await?;
            let flags = rx.read_u8().await?;
            anyhow::ensure!(flags & 0xf0 == 0, "invalid auxiliary path flags");
            let remote_up = DirectionRole::from_bits(flags & 0x03)?;
            let remote_down = DirectionRole::from_bits((flags >> 2) & 0x03)?;
            anyhow::ensure!(
                remote_up != DirectionRole::None || remote_down != DirectionRole::None,
                "empty auxiliary path selection"
            );
            anyhow::ensure!(
                selected(direct, &conn).is_some_and(|(a, _)| a == addr)
                    && selected(direct, &session.conn)
                        .is_some_and(|(_, p)| distinct_paths(&p, &aux_identity)),
                "auxiliary path converged during measurement"
            );
            #[cfg(target_os = "android")]
            let lease = None;
            #[cfg(not(target_os = "android"))]
            let lease = ();
            session.install_bulk(
                conn.clone(),
                addr,
                aux_identity,
                remote_down,
                remote_up,
                lease,
            )?;
            tx.write_u8(1).await?;
            Ok(())
        };
        tokio::select! {
            _ = session.conn.closed() => anyhow::bail!("primary closed"),
            result = timeout(SETUP, accept) => result??,
        }
        candidate.0.take();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_paths_checks_local_and_remote_ips_for_multi_nic_and_same_nic_dedup() {
        let wifi: IpAddr = "192.168.1.10".parse().unwrap();
        let cell: IpAddr = "100.64.2.5".parse().unwrap();
        let server: IpAddr = "203.0.113.10".parse().unwrap();
        let server_alt: IpAddr = "203.0.113.11".parse().unwrap();

        let p_wifi = PathIdentity::Direct {
            local: Some(wifi),
            remote: server,
        };
        let p_wifi_dup = PathIdentity::Direct {
            local: Some(wifi),
            remote: server,
        };
        let p_cell_same_remote = PathIdentity::Direct {
            local: Some(cell),
            remote: server,
        };
        let p_unknown_local = PathIdentity::Direct {
            local: None,
            remote: server,
        };
        let p_other_remote = PathIdentity::Direct {
            local: Some(wifi),
            remote: server_alt,
        };
        let relay = PathIdentity::Other(TransportAddr::Relay(
            "https://relay.example/".parse().unwrap(),
        ));

        // Same local NIC -> same remote IP is rejected (prevents system vs bypass competition).
        assert!(!distinct_paths(&p_wifi, &p_wifi_dup));
        // Unknown local IP -> same remote IP is conservatively rejected.
        assert!(!distinct_paths(&p_wifi, &p_unknown_local));
        // Different local NIC (Wi-Fi vs Cellular/Ethernet) -> same single remote IP is allowed!
        assert!(distinct_paths(&p_wifi, &p_cell_same_remote));
        // Different remote IP is allowed.
        assert!(distinct_paths(&p_wifi, &p_other_remote));
        // Direct vs relay is allowed.
        assert!(distinct_paths(&p_wifi, &relay));
    }
}
