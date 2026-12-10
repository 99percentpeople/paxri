//! Physical path identities and eligible alternate routes.
#[cfg(target_os = "android")]
use super::PREPARE_INTERFACE_TIMEOUT;
use super::{Bulk, DIRECT_CANDIDATE_LIMIT, SecondaryLease, state::FailureKind};
use crate::journal::ConnectionLog;
use crate::gateway::egress::{PhysicalInterface, Reachability};
use std::time::Duration;
use iroh::{
    EndpointId, TransportAddr,
    endpoint::{Connection, LocalTransportAddr},
};
#[cfg(target_os = "android")]
use paxri_core::network_log::{EventKind, Level};
use std::{
    collections::BTreeSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
};
#[cfg(target_os = "android")]
use tokio::time::Instant;

/// Prefer known reachable paths while giving alternatives a bounded chance.
/// This is candidate exploration, not a bandwidth or interface score.
pub(super) fn order_direct_candidates(
    candidates: &mut [TransportAddr],
    interface: &PhysicalInterface,
    peer: EndpointId,
    cursor: usize,
) {
    let rank = |addr: &TransportAddr| interface.direct_reachability(peer, addr).rank();
    candidates.sort_by_cached_key(&rank);
    let mixed_candidates = candidates.first().is_some_and(|addr| {
        matches!(interface.direct_reachability(peer, addr), Reachability::Reachable(_))
    }) && candidates.iter().any(|addr| {
        interface.direct_reachability(peer, addr) == Reachability::Unknown
    });
    for group in candidates.chunk_by_mut(|a, b| rank(a) == rank(b)) {
        let group_cursor = if mixed_candidates
            && interface.direct_reachability(peer, &group[0]) != Reachability::Failed
        {
            cursor / 2
        } else {
            cursor
        };
        let start = group_cursor % group.len();
        group.rotate_left(start);
    }
    // A reachable path can be rejected as redundant and consume the entire
    // phase budget. Alternate first-slot exploration with proven-path priority;
    // both groups advance with that cadence so neither skips a subset.
    let explore_slot = if cursor % 2 == 0 { DIRECT_CANDIDATE_LIMIT - 1 } else { 0 };
    if let Some(unknown) = candidates.iter().position(|addr| {
        interface.direct_reachability(peer, addr) == Reachability::Unknown
    }) && unknown > explore_slot
    {
        candidates[explore_slot..=unknown].rotate_right(1);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PathIdentity {
    Direct {
        local_if: Option<u64>,
        local_ip: Option<IpAddr>,
        remote: IpAddr,
    },
    Turn {
        local_if: Option<u64>,
        local_ip: Option<IpAddr>,
        carrier: Option<paxri_config::Url>,
        remote: TransportAddr,
    },
    Relay {
        local_if: Option<u64>,
        local_ip: Option<IpAddr>,
        url: Option<paxri_config::Url>,
        remote: TransportAddr,
    },
    Other(TransportAddr),
}

impl PathIdentity {
    pub(super) fn local_if(&self) -> Option<u64> {
        match self {
            Self::Direct { local_if, .. }
            | Self::Turn { local_if, .. }
            | Self::Relay { local_if, .. } => *local_if,
            Self::Other(_) => None,
        }
    }

    pub(super) fn local_ip(&self) -> Option<IpAddr> {
        match self {
            Self::Direct { local_ip, .. }
            | Self::Turn { local_ip, .. }
            | Self::Relay { local_ip, .. } => *local_ip,
            Self::Other(_) => None,
        }
    }

    pub(super) fn is_direct(&self) -> bool {
        matches!(self, Self::Direct { .. })
    }
}

pub(super) fn os_local_ip_for(remote: SocketAddr) -> Option<IpAddr> {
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

pub(super) fn distinct_paths(a: &PathIdentity, b: &PathIdentity) -> bool {
    // Distinct local physical interfaces always represent distinct local paths across all carriers.
    if let (Some(ifa), Some(ifb)) = (a.local_if(), b.local_if())
        && ifa != ifb
    {
        return true;
    }
    if let (Some(ipa), Some(ipb)) = (a.local_ip(), b.local_ip())
        && ipa != ipb
    {
        return true;
    }
    match (a, b) {
        (
            PathIdentity::Direct {
                local_if: ifa,
                local_ip: la,
                remote: ra,
            },
            PathIdentity::Direct {
                local_if: ifb,
                local_ip: lb,
                remote: rb,
            },
        ) => {
            ra != rb
                || (ifa.is_some() && ifb.is_some() && ifa != ifb)
                || (la.is_some() && lb.is_some() && la != lb)
        }
        // A 1-NIC peer paired with a multihomed peer receives a distinct per-session TURN/Relay
        // CustomAddr even when its own local NIC matches primary; same remote address converges.
        (PathIdentity::Turn { remote: ra, .. }, PathIdentity::Turn { remote: rb, .. }) => ra != rb,
        (PathIdentity::Relay { remote: ra, .. }, PathIdentity::Relay { remote: rb, .. }) => {
            ra != rb
        }
        (PathIdentity::Other(ra), PathIdentity::Other(rb)) => ra != rb,
        _ => true,
    }
}

pub(super) fn carrier_converged(
    primary: &PathIdentity,
    aux: &PathIdentity,
    bound_local_if: Option<u64>,
) -> bool {
    if !distinct_paths(primary, aux) {
        return true;
    }
    if let (Some(p_if), Some(b_if)) = (primary.local_if(), bound_local_if)
        && p_if == b_if
    {
        return true;
    }
    false
}

pub(super) fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_link_local()
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

pub(super) fn same_private_subnet(a: IpAddr, b: IpAddr) -> bool {
    match (a, b) {
        (IpAddr::V4(a), IpAddr::V4(b)) => a.octets()[..3] == b.octets()[..3],
        (IpAddr::V6(a), IpAddr::V6(b)) => a.octets()[..8] == b.octets()[..8],
        _ => false,
    }
}

#[derive(Debug)]
pub(super) enum AuxCarrier {
    Direct { secondary_if: Option<u64> },
    Turn(crate::gateway::turn::AuxTurn),
    Relay(crate::gateway::aux_relay::AuxRelayHandle),
}

impl AuxCarrier {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Direct { .. } => "direct/existing",
            Self::Turn(_) => "aux-turn",
            Self::Relay(_) => "aux-relay",
        }
    }

    pub(super) fn bound_local_if(&self) -> Option<u64> {
        match self {
            Self::Direct { secondary_if } => *secondary_if,
            Self::Turn(turn) => turn.bound_local_if,
            Self::Relay(relay) => relay.local_if,
        }
    }

    pub(super) fn describe(&self) -> String {
        match self {
            Self::Direct { .. } => "direct/existing".into(),
            Self::Turn(turn) => format!("aux-turn({}, if={:?})", turn.carrier, turn.local_if),
            Self::Relay(relay) => format!("aux-relay({}, if={:?})", relay.url, relay.local_if),
        }
    }
}

/// Preparation needs a known primary/default physical interface. Bypass permission
/// alone is not evidence of another physical path. One Wi-Fi route may wake cellular.
pub(super) fn permits_secondary_prepare(primary_if: Option<u64>, default_if: Option<u64>) -> bool {
    primary_if.is_some() || default_if.is_some()
}

impl Bulk {
    pub(super) fn path_identity(
        &self,
        peer: EndpointId,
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
                let local_if = local_ip.and_then(|ip| self.multi_routes.interface_for_ip(ip));
                PathIdentity::Direct {
                    local_if,
                    local_ip,
                    remote: sock.ip(),
                }
            }
            TransportAddr::Custom(addr) if addr.id() == crate::gateway::direct::ID => {
                match crate::gateway::direct::address(addr) {
                    Some(sock) => {
                        let local_ip = self.direct.as_ref().and_then(|d| d.local_ip(addr));
                        let local_if = self
                            .direct
                            .as_ref()
                            .and_then(|d| d.interface_id(addr))
                            .or_else(|| {
                                local_ip.and_then(|ip| self.multi_routes.interface_for_ip(ip))
                            });
                        PathIdentity::Direct {
                            local_if,
                            local_ip,
                            remote: sock.ip(),
                        }
                    }
                    None => PathIdentity::Other(remote.clone()),
                }
            }
            TransportAddr::Custom(addr) if addr.id() == crate::gateway::turn::ID => {
                let local_ip = self.turn.as_ref().and_then(|t| t.local_ip(peer, addr));
                let local_if = self
                    .turn
                    .as_ref()
                    .and_then(|t| t.local_interface(peer, addr))
                    .or_else(|| local_ip.and_then(|ip| self.multi_routes.interface_for_ip(ip)))
                    .or_else(|| self.multi_routes.default_interface_id());
                let carrier = self.turn.as_ref().and_then(|t| t.carrier(peer, addr));
                PathIdentity::Turn {
                    local_if,
                    local_ip,
                    carrier,
                    remote: remote.clone(),
                }
            }
            TransportAddr::Custom(addr) if addr.id() == crate::gateway::aux_relay::ID => {
                let local_ip = self.aux_relay.as_ref().and_then(|r| r.local_ip(peer, addr));
                let local_if = self
                    .aux_relay
                    .as_ref()
                    .and_then(|r| r.local_interface(peer, addr))
                    .or_else(|| local_ip.and_then(|ip| self.multi_routes.interface_for_ip(ip)));
                let url = self.aux_relay.as_ref().and_then(|r| r.url(peer, addr));
                PathIdentity::Relay {
                    local_if,
                    local_ip,
                    url,
                    remote: remote.clone(),
                }
            }
            TransportAddr::Relay(url) => {
                let paxri_url: paxri_config::Url = url.clone().into();
                let local_if = self
                    .multi_routes
                    .selected_interface_id(&paxri_url)
                    .or_else(|| self.multi_routes.default_interface_id());
                PathIdentity::Relay {
                    local_if,
                    local_ip: None,
                    url: Some(paxri_url),
                    remote: remote.clone(),
                }
            }
            _ => PathIdentity::Other(remote.clone()),
        }
    }

    /// Immediately pin `conn.preferred` to its initial path so iroh's per-peer path selector
    /// excludes this auxiliary connection before any candidate carrier is probed. Otherwise an
    /// unpinned inbound auxiliary connection can leak `AuxRelay`/`AuxTURN`/secondary-NIC paths
    /// into the primary connection's global `selected_path`.
    pub(super) async fn isolate_auxiliary_connection(
        &self,
        conn: &Connection,
    ) -> anyhow::Result<()> {
        let initial = {
            let paths = conn.paths();
            paths
                .iter()
                .find(|p| p.is_selected())
                .map(|p| p.remote_addr().clone())
        }
        .ok_or_else(|| anyhow::anyhow!("auxiliary connection has no selected control path"))?;
        let pinned = tokio::time::timeout(
            super::CARRIER_VALIDATE_TIMEOUT,
            self.endpoint.prefer_connection_path(conn, initial),
        )
        .await
        .map_err(|_| anyhow::anyhow!("pinning auxiliary control path timed out"))?;
        anyhow::ensure!(pinned, "endpoint rejected auxiliary control path pin");
        Ok(())
    }

    pub(super) fn selected(&self, conn: &Connection) -> Option<(TransportAddr, PathIdentity)> {
        let peer = conn.remote_id();
        conn.paths().iter().find(|p| p.is_selected()).map(|p| {
            let remote = p.remote_addr().clone();
            let identity = self.path_identity(peer, &remote, Some(p.local_addr()));
            (remote, identity)
        })
    }

    pub(super) fn secondary_interfaces(
        &self,
        primary_if: Option<u64>,
    ) -> Vec<Arc<crate::gateway::egress::PhysicalInterface>> {
        let snapshot = self.multi_routes.topology().snapshot();
        let candidates = &snapshot.physical;
        let primary_if = primary_if.or_else(|| {
            candidates
                .iter()
                .find(|c| c.network.default)
                .map(|c| c.network.id)
        });
        if candidates.len() < 2 || !candidates.iter().any(|c| Some(c.network.id) == primary_if) {
            return Vec::new();
        }
        candidates.iter()
            .filter(|c| Some(c.network.id) != primary_if)
            .cloned()
            .collect()
    }

    pub(super) fn can_wake_secondary(&self, primary_if: Option<u64>) -> bool {
        if !permits_secondary_prepare(primary_if, self.multi_routes.default_interface_id()) {
            return false;
        }
        #[cfg(target_os = "android")]
        {
            self.multi_routes.topology().snapshot().can_request_cellular()
        }
        #[cfg(not(target_os = "android"))]
        {
            false
        }
    }

    pub(super) fn known_relay_urls(&self, interface: Option<&PhysicalInterface>) -> Vec<paxri_config::Url> {
        let rows = self.relay_status.borrow();
        // A relay that fails on the default network may be reachable on the
        // selected secondary. Keep configured and directory nodes as fallbacks.
        let mut urls: Vec<_> = rows.iter().map(|r| r.url.clone()).collect();
        urls.sort_by_cached_key(|url| {
            if let Some(interface) = interface {
                interface.node_reachability(url).rank()
            } else {
                rows.iter().find(|r| &r.url == url).map_or(Reachability::Unknown, |r| {
                    if r.connected || r.rtt_ms.is_some() {
                        Reachability::Reachable(r.rtt_ms.map(Duration::from_millis))
                    } else {
                        Reachability::Unknown
                    }
                }).rank()
            }
        });
        let mut seen: BTreeSet<paxri_config::Url> =
            urls.iter().map(paxri_config::relay_url_key).collect();
        for home in self.endpoint.addr().relay_urls() {
            let u: paxri_config::Url = home.clone().into();
            if seen.insert(paxri_config::relay_url_key(&u)) {
                urls.push(u);
            }
        }
        urls.truncate(8);
        urls
    }

    pub(super) fn shared_relay_urls(
        &self,
        peer_relays: &[paxri_config::Url],
        interface: Option<&PhysicalInterface>,
    ) -> Vec<paxri_config::Url> {
        let peer_keys: BTreeSet<paxri_config::Url> = peer_relays
            .iter()
            .map(paxri_config::relay_url_key)
            .collect();
        let mut shared: Vec<paxri_config::Url> = self
            .known_relay_urls(interface)
            .into_iter()
            .filter(|u| peer_keys.contains(&paxri_config::relay_url_key(u)))
            .collect();
        // A nonempty intersection of the two shortlists must not hide a usable
        // peer fallback outside our top eight. Dial-time allowed_url checks still
        // require local directory/configuration or authenticated endpoint knowledge.
        let mut seen: BTreeSet<_> = shared.iter().map(paxri_config::relay_url_key).collect();
        for u in peer_relays {
            if matches!(u.scheme(), "http" | "https")
                && seen.insert(paxri_config::relay_url_key(u))
            {
                shared.push(u.clone());
            }
        }
        if let Some(interface) = interface {
            shared.sort_by_cached_key(|url| interface.node_reachability(url).rank());
        }
        shared
    }

    /// Only the selected secondary physical interface provides candidates for this attempt.
    /// Multiple IP aliases on one NIC do not establish independent capacity.
    pub(super) async fn direct_candidates(&self, primary: &Connection, secondary: &PhysicalInterface) -> Vec<TransportAddr> {
        let Some((current_addr, current_id)) = self.selected(primary) else {
            return Vec::new();
        };
        let Some(info) = self.endpoint.remote_info(primary.remote_id()).await else {
            return Vec::new();
        };
        let paths = primary.paths();
        // Recheck after the async remote-info lookup. The chosen interface may
        // have disappeared or become the primary while obtaining candidates.
        if !self.secondary_interfaces(current_id.local_if()).iter().any(|interface| interface.shares_binding(secondary)) {
            return Vec::new();
        }
        let secondary_id = secondary.network.id;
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

        let mut addrs: Vec<(TransportAddr, bool, bool)> = Vec::new();
        let mut seen_direct: BTreeSet<(Option<u64>, Option<IpAddr>, SocketAddr)> = BTreeSet::new();

        for remote in info.into_addrs().map(|i| i.into_addr()) {
            match &remote {
                TransportAddr::Ip(sock) => {
                    let ok = sock.port() != 0
                        && !sock.ip().is_unspecified()
                        && !sock.ip().is_multicast()
                        && (loopback || !sock.ip().is_loopback());
                    if !ok {
                        continue;
                    }
                    peer_ips.insert(*sock);
                    // When primary is already on TURN/Relay, skip unvalidated same-NIC direct IPs.
                    let live_on_primary = paths.iter().any(|p| p.remote_addr() == &remote);
                    if !current_id.is_direct() && !live_on_primary {
                        continue;
                    }
                    let local = paths
                        .iter()
                        .find(|p| p.remote_addr() == &remote)
                        .map(|p| p.local_addr().clone());
                    let cand_id = self.path_identity(primary.remote_id(), &remote, local.as_ref());
                    if !distinct_paths(&current_id, &cand_id) {
                        continue;
                    }
                    let cross_nic = cand_id.local_if() == Some(secondary_id);
                    if !cross_nic {
                        continue;
                    }
                    if !seen_direct.insert((cand_id.local_if(), cand_id.local_ip(), *sock)) {
                        continue;
                    }
                    addrs.push((remote, cross_nic, false));
                }
                TransportAddr::Custom(a) if a.id() == crate::gateway::direct::ID => {
                    if let Some(sock) = crate::gateway::direct::address(a) {
                        peer_ips.insert(sock);
                    }
                }
                _ => {}
            }
        }

        if let Some(direct) = &self.direct {
            let primary_if = current_id.local_if();
            for peer_sock in peer_ips {
                for (if_id, local_ip, custom_addr) in direct.candidate_paths(peer_sock) {
                    if primary_if == Some(if_id) || secondary_id != if_id {
                        continue;
                    }
                    let cand_id = PathIdentity::Direct {
                        local_if: Some(if_id),
                        local_ip: Some(local_ip),
                        remote: peer_sock.ip(),
                    };
                    if !distinct_paths(&current_id, &cand_id) {
                        continue;
                    }
                    if !seen_direct.insert((Some(if_id), Some(local_ip), peer_sock)) {
                        continue;
                    }
                    let cross_subnet_private = is_private_ip(peer_sock.ip())
                        && !same_private_subnet(local_ip, peer_sock.ip());
                    // On a relayed/TURN primary, do not burn direct timeout on cross-subnet private LAN IPs.
                    if !current_id.is_direct() && cross_subnet_private {
                        continue;
                    }
                    addrs.push((custom_addr, true, cross_subnet_private));
                }
            }
        }

        // Seed exploration with live paths and matching scope/global addresses.
        addrs.sort_by_key(|(addr, cross_nic, cross_subnet_private)| {
            (
                !*cross_nic,
                !paths.iter().any(|p| p.remote_addr() == addr),
                *cross_subnet_private,
                addr.clone(),
            )
        });
        let mut candidates: Vec<_> = addrs.into_iter().map(|(addr, _, _)| addr).collect();
        if !candidates.is_empty() {
            order_direct_candidates(
                &mut candidates,
                secondary,
                primary.remote_id(),
                self.next_direct_cursor(secondary_id),
            );
        }
        candidates
    }

    #[cfg(target_os = "android")]
    pub(super) async fn prepare_secondary_interface(
        &self,
        primary_if: Option<u64>,
        journal: &ConnectionLog,
        side: &str,
    ) -> (SecondaryLease, Option<FailureKind>) {
        use crate::gateway::egress::android::{
            SecondaryPrepareOutcome, prepare_secondary_interface,
        };
        if !self.can_wake_secondary(primary_if) {
            return (None, None);
        }
        let start = Instant::now();
        match prepare_secondary_interface(self.multi_routes.topology(), PREPARE_INTERFACE_TIMEOUT).await {
            SecondaryPrepareOutcome::Ready(lease) => {
                let count = self.multi_routes.interface_count();
                self.log_event(
                    journal,
                    EventKind::Connection,
                    Level::Info,
                    format!(
                        "Auxiliary ({side}): secondary interface ready ({count} interfaces, lease={}) in {} ms",
                        lease.is_some(),
                        start.elapsed().as_millis()
                    ),
                );
                (lease, None)
            }
            SecondaryPrepareOutcome::NotApplicable => (None, None),
            SecondaryPrepareOutcome::Unavailable => {
                self.log_event(
                    journal,
                    EventKind::Connection,
                    Level::Info,
                    format!(
                        "Auxiliary ({side}): cellular unavailable after {} ms",
                        start.elapsed().as_millis()
                    ),
                );
                (None, Some(FailureKind::NoSecondaryInterface))
            }
            SecondaryPrepareOutcome::TimedOut => {
                self.log_event(
                    journal,
                    EventKind::Connection,
                    Level::Info,
                    format!(
                        "Auxiliary ({side}): cellular bring-up timed out after {} ms",
                        start.elapsed().as_millis()
                    ),
                );
                (None, Some(FailureKind::NoSecondaryInterface))
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    pub(super) async fn prepare_secondary_interface(
        &self,
        _primary_if: Option<u64>,
        _journal: &ConnectionLog,
        _side: &str,
    ) -> (SecondaryLease, Option<FailureKind>) {
        ((), None)
    }
}
