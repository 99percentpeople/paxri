//! Measurements used to rank validated paths on the admitted primary connection.
mod stability;
use paxri_core::tuning::relay::RTT_VALIDITY_MS;
use stability::Challenge;
use super::{aux_relay, direct, turn, telemetry::{ConnectionTelemetry, PathReading, RttSample as Sample, SNAPSHOT_MAX_AGE}};
use iroh::{
    Endpoint, RelayUrl, TransportAddr,
    endpoint::{
        Connection,
        transports::{FourTuple, PathSelection, PathSelectionContext, PathSelector},
    },
};
use paxri_config::{Url, nodes::TurnEndpoint, relay_url_key};
use paxri_core::connection::{PathKind, RelayNodeStatus, TurnProbes, unix_time_ms};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const MARGIN: Duration = Duration::from_millis(5);
// Fits the existing 4096-byte admission frame including device name and capabilities.
const MAX_ROWS: usize = 32;

// A canonical node fingerprint identifies a measurement without disclosing private URLs.
pub(super) fn fingerprint(value: &str) -> String {
    blake3::hash(value.as_bytes()).to_hex()[..32].to_owned()
}

pub(super) fn kind(address: &TransportAddr) -> PathKind {
    match address {
        TransportAddr::Ip(_) => PathKind::Direct,
        TransportAddr::Relay(_) => PathKind::Relay,
        TransportAddr::Custom(a) if a.id() == direct::ID => PathKind::Direct,
        TransportAddr::Custom(a) if a.id() == turn::ID => PathKind::Turn,
        TransportAddr::Custom(a) if a.id() == aux_relay::ID => PathKind::Relay,
        _ => PathKind::Other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Leg {
    ms: u32,
    expires: i64,
}

impl Leg {
    fn fresh(self, now: i64) -> Option<Duration> {
        (1..=RTT_VALIDITY_MS)
            .contains(&self.expires.saturating_sub(now))
            .then(|| Duration::from_millis(self.ms.into()))
    }
}

// Wire values are (RTT in ms, remaining validity in ms). Clocks need not agree.
pub(super) type Report = BTreeMap<String, (u32, u32)>;
pub(super) type PeerLegs = BTreeMap<String, Leg>;

pub(super) fn received(report: Report, now: i64) -> PeerLegs {
    report
        .into_iter()
        .take(MAX_ROWS)
        .filter_map(|(key, (ms, ttl))| {
            (matches!(key.len(), 32 | 64)
                && key.bytes().all(|b| b.is_ascii_hexdigit())
                && i64::from(ttl) <= RTT_VALIDITY_MS)
                .then_some((
                    key,
                    Leg {
                        ms,
                        expires: now.saturating_add(ttl.into()),
                    },
                ))
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Observations(BTreeMap<String, (Url, Leg)>);

impl Observations {
    fn collect(relays: &[RelayNodeStatus], turn: &TurnProbes) -> Self {
        let rows = relays
            .iter()
            .map(|r| (r.url.clone(), r.rtt_ms, r.checked_at_ms))
            .chain(
                turn.iter()
                    .map(|(url, r)| (url.clone(), r.rtt_ms, r.checked_at_ms)),
            );
        Self(
            rows.filter_map(|(url, ms, checked)| {
                let leg = Leg {
                    ms: ms?.try_into().ok()?,
                    expires: checked?.saturating_add(RTT_VALIDITY_MS),
                };
                let key = match url.scheme() {
                    "turn" | "turns" => {
                        let host = TurnEndpoint::parse(&url).ok()?.host;
                        fingerprint(&host) + &fingerprint(url.as_str())
                    }
                    _ => fingerprint(relay_url_key(&url).as_str()),
                };
                Some((key, (url, leg)))
            })
            .collect(),
        )
    }

    pub(super) fn report(&self, now: i64) -> Report {
        let mut rows: Vec<_> = self
            .0
            .iter()
            .filter(|(_, (_, leg))| leg.fresh(now).is_some())
            .collect();
        rows.sort_by_key(|(key, (_, leg))| (leg.ms, *key));
        rows.into_iter()
            .take(MAX_ROWS)
            .map(|(key, (_, leg))| (key.clone(), (leg.ms, (leg.expires - now) as u32)))
            .collect()
    }

    fn leg(&self, key: &str, now: i64) -> Option<Duration> {
        self.0.get(key)?.1.fresh(now)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Policy {
    local: watch::Sender<Observations>,
    // Keyed by the primary admission's live QUIC connection, including during replacement.
    remote: Arc<RwLock<BTreeMap<usize, PeerLegs>>>,
    challenges: Arc<Mutex<BTreeMap<usize, Option<Challenge>>>>,
}

impl Policy {

    pub(super) fn monitor(
        &self,
        endpoint: Endpoint,
        mut relays: watch::Receiver<Vec<RelayNodeStatus>>,
        mut turns: watch::Receiver<TurnProbes>,
    ) {
        let local = self.local.clone();
        tokio::spawn(async move {
            loop {
                let next =
                    Observations::collect(&relays.borrow_and_update(), &turns.borrow_and_update());
                local.send_if_modified(|previous| {
                    if *previous == next {
                        return false;
                    }
                    *previous = next;
                    true
                });
                tokio::select! {
                    _ = endpoint.closed() => return,
                    result = relays.changed() => if result.is_err() { return; },
                    result = turns.changed() => if result.is_err() { return; },
                }
            }
        });
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<Observations> {
        self.local.subscribe()
    }

    pub(super) fn update(&self, id: usize, legs: PeerLegs) {
        self.remote
            .write()
            .expect("peer leg measurements")
            .insert(id, legs);
    }

    pub(super) fn forget(&self, id: usize) -> bool {
        self.remote
            .write()
            .expect("peer leg measurements")
            .remove(&id)
            .is_some()
    }

    pub(super) fn admitted(&self, id: usize) {
        self.challenges.lock().expect("path confirmations").insert(id, None);
    }

    pub(super) fn finished(&self, id: usize) {
        self.challenges.lock().expect("path confirmations").remove(&id);
        self.forget(id);
    }

    pub(super) fn confirming(&self, id: usize) -> bool {
        self.challenges.lock().expect("path confirmations").get(&id).is_some_and(Option::is_some)
    }

    pub(super) fn turn_estimate(&self, id: usize, url: &Url) -> Option<Duration> {
        let host = fingerprint(&TurnEndpoint::parse(url).ok()?.host);
        let now = unix_time_ms();
        let local = self
            .local
            .borrow()
            .leg(&(host.clone() + &fingerprint(url.as_str())), now)?;
        let remote = self.remote.read().expect("peer leg measurements");
        // Each end may only be able to reach a different carrier on this host.
        let other = remote
            .get(&id)?
            .iter()
            .filter(|(key, _)| key.len() == 64 && key.starts_with(&host))
            .filter_map(|(_, leg)| leg.fresh(now))
            .min()?;
        Some(local + other)
    }

    pub(super) fn relay_candidates(&self, paths: &[PathReading]) -> RelayCandidates {
        let mut candidates = RelayCandidates::default();
        for path in paths.iter() {
            let score = Score::new(
                kind(&path.remote) == PathKind::Direct,
                path.stats.min_rtt,
            );
            if path.selected {
                candidates.primary = Some(score);
            }
            if score.relay && candidates.best_relay.is_none_or(|old| score.rank() < old.rank()) {
                candidates.best_relay = Some(score);
            }
        }
        candidates
    }

    pub(super) async fn recheck(&self, endpoint: &Endpoint, conn: &Connection, telemetry: &ConnectionTelemetry, attempt: usize) {
        let now = unix_time_ms();
        let paths = telemetry.paths(conn, SNAPSHOT_MAX_AGE);
        let open = self.relay_candidates(&paths);
        let candidates = {
            let local = self.local.borrow();
            let remote = self.remote.read().expect("peer leg measurements");
            let peer = remote.get(&conn.stable_id());
            let mut candidates: Vec<_> = local
                .0
                .iter()
                .filter_map(|(key, (url, leg))| {
                    if !matches!(url.scheme(), "https" | "http") {
                        return None;
                    }
                    let sum = leg.fresh(now)? + peer?.get(key)?.fresh(now)?;
                    if paths
                        .iter()
                        .any(|p| matches!(&p.remote, TransportAddr::Relay(r) if relay_url_key(r) == relay_url_key(url)))
                    {
                        return None;
                    }
                    if !open.worth_probing(sum) {
                        return None;
                    }
                    Some((sum, RelayUrl::from(url.clone())))
                })
                .collect();
            candidates.sort_unstable();
            candidates
        };
        let mut closed = BTreeSet::new();
        if conn.side().is_client() {
            let homes: Vec<_> = endpoint
                .addr()
                .relay_urls()
                .map(|url| relay_url_key(url))
                .collect();
            let mut extra_relays: Vec<_> = paths
                .iter()
                .filter_map(|p| {
                    if p.selected {
                        return None;
                    }
                    let TransportAddr::Relay(url) = &p.remote else {
                        return None;
                    };
                    if homes.iter().any(|h| *h == relay_url_key(url)) {
                        return None;
                    }
                    Some((p.stats.min_rtt, p.remote.clone()))
                })
                .collect();
            if extra_relays.len() > 1 {
                extra_relays.sort_unstable_by_key(|(rtt, _)| *rtt);
                for (_, addr) in extra_relays.into_iter().skip(1) {
                    endpoint.close_connection_path(conn, addr.clone()).await;
                    closed.insert(addr);
                }
            }
            let mut extra_direct: Vec<_> = paths
                .iter()
                .filter_map(|p| {
                    if p.selected {
                        return None;
                    }
                    if !matches!(
                        &p.remote,
                        TransportAddr::Custom(a) if a.id() == super::direct::ID
                    ) {
                        return None;
                    }
                    Some((p.stats.min_rtt, p.remote.clone()))
                })
                .collect();
            if extra_direct.len() > 1 {
                extra_direct.sort_unstable_by_key(|(rtt, _)| *rtt);
                for (_, addr) in extra_direct.into_iter().skip(1) {
                    endpoint.close_connection_path(conn, addr.clone()).await;
                    closed.insert(addr);
                }
            }
        }
        if let Some((_, first)) = candidates.first() {
            // Always try the best estimate. Rotate one fallback in case validation
            // fails even though both gateways can reach the server individually.
            let others = &candidates[1..];
            let second = (!others.is_empty()).then(|| &others[attempt % others.len()].1);
            for url in std::iter::once(first).chain(second) {
                endpoint.connect_path_relay(url.clone()).await;
                endpoint
                    .probe_connection_path(conn, TransportAddr::Relay(url.clone()))
                    .await;
            }
        }
        // Confirmations need a fresh ACK baseline after candidate setup.
        let active: Vec<_> = telemetry.paths(conn, Duration::ZERO)
            .into_iter()
            .filter(|p| !closed.contains(&p.remote) && paths.iter().any(|old| old.id == p.id))
            .map(|p| (p.remote, p.id, Sample::from_stats(&p.stats)))
            .collect();
        for (addr, _, _) in &active {
            endpoint.probe_connection_path(conn, addr.clone()).await;
        }
        // A lone PING on an idle path may wait for the peer's delayed-ACK timer.
        // Send a second packet to every open path when comparing alternatives so
        // neither the selected path nor any standby carries a delayed-ACK penalty.
        if active.len() > 1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
            for (addr, _, _) in &active {
                endpoint.probe_connection_path(conn, addr.clone()).await;
            }
            let wait = active
                .iter()
                .map(|(_, _, sample)| sample.rtt)
                .max()
                .unwrap_or(Duration::from_millis(50))
                .saturating_mul(2)
                .clamp(Duration::from_millis(40), Duration::from_millis(500));
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20).min(deadline - now)).await;
                let current = telemetry.paths(conn, Duration::ZERO);
                let ready = active.iter().all(|(_, id, before)| {
                    current.iter().find(|p| p.id == *id).is_none_or(|p| {
                        Sample::from_stats(&p.stats).acks > before.acks
                    })
                });
                if ready {
                    break;
                }
            }
            endpoint.select_paths(conn.remote_id()).await;
        } else if !active.is_empty() && !paths.iter().any(|p| p.selected) {
            endpoint.select_paths(conn.remote_id()).await;
        }
    }
}

fn bias(rtt: Duration) -> Duration {
    MARGIN.max(rtt / 10)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Score {
    cost: Duration,
    relay: bool,
}

#[derive(Default)]
pub(super) struct RelayCandidates {
    primary: Option<Score>,
    best_relay: Option<Score>,
}

impl RelayCandidates {
    fn worth_probing(&self, sum: Duration) -> bool {
        let candidate = Score::new(false, sum);
        self.primary.is_none_or(|old| candidate.replaces(old))
            || (self.primary.is_some_and(|old| !old.relay)
                && self.best_relay.is_none_or(|old| candidate.replaces(old)))
    }

    pub(super) fn wants_turn(&self, estimate: impl FnOnce() -> Option<Duration>) -> bool {
        self.primary.is_some_and(|old| {
            old.relay || estimate().is_some_and(|sum| self.worth_probing(sum))
        })
    }
}

impl Score {
    fn new(direct: bool, rtt: Duration) -> Self {
        Self {
            cost: rtt,
            relay: !direct,
        }
    }

    fn effective(self) -> Duration {
        if self.relay {
            self.cost.saturating_add(bias(self.cost))
        } else {
            self.cost
        }
    }

    fn rank(self) -> (Duration, bool) {
        (self.effective(), self.relay)
    }

    fn replaces(self, old: Self) -> bool {
        self.effective().saturating_add(bias(old.cost)) <= old.effective()
    }
}

impl PathSelector for Policy {
    fn sort_initial_paths(&self, paths: &mut [FourTuple]) {
        let now = unix_time_ms();
        let local = self.local.borrow();
        paths.sort_by_cached_key(|path| match path {
            FourTuple::Ip { .. } => (0, Duration::ZERO),
            FourTuple::Custom { remote, .. } if remote.id() == direct::ID => (0, Duration::ZERO),
            FourTuple::Relay { url, .. } => (
                1,
                local
                    .leg(&fingerprint(relay_url_key(url).as_str()), now)
                    .unwrap_or(Duration::MAX),
            ),
            _ => (2, Duration::ZERO),
        });
    }

    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let mut best: Option<(Score, _, Sample)> = None;
        let mut current: Option<(Score, Sample, Option<usize>)> = None;
        for path in ctx.paths() {
            let Some(stats) = path.stats() else { continue };
            let tuple = path.network_path();
            let addr: TransportAddr = tuple.remote().into();
            if matches!(&addr, TransportAddr::Custom(c) if c.id() == aux_relay::ID) {
                continue;
            }
            let score = Score::new(kind(&addr) == PathKind::Direct, stats.min_rtt);
            log::trace!(
                "QUIC path {addr}: RTT {:?}, min RTT {:?}, effective {:?}",
                stats.rtt,
                stats.min_rtt,
                score.effective(),
            );
            let sample = Sample::from_stats(&stats);
            if ctx.current() == Some(tuple)
                && current.as_ref().is_none_or(|(s, _, _)| score.rank() < s.rank())
            {
                current = Some((score, sample, path.connection_id()));
            }
            if best.as_ref().is_none_or(|(s, _, _)| score.rank() < s.rank()) {
                best = Some((score, path, sample));
            }
        }
        let mut selection = PathSelection::none();
        if let Some((score, path, sample)) = best {
            let id = path.connection_id();
            let mut states = self.challenges.lock().expect("path confirmations");
            let state = id.and_then(|id| states.get_mut(&id));
            let switch = match (ctx.current(), current, state) {
                // Startup and loss have no usable incumbent to protect.
                (_, None, pending) => {
                    if let Some(pending) = pending { *pending = None; }
                    true
                }
                (Some(tuple), Some((old, active, owner)), Some(pending)) if owner == id =>
                    Challenge::confirm(pending, Instant::now(), tuple, path.network_path(), [active, sample], old, score),
                (_, Some(_), Some(pending)) => {
                    *pending = None;
                    false
                }
                // Before admission the handshake can still move to a direct path.
                (_, Some((old, ..)), _) => !score.relay && score.replaces(old),
            };
            if switch { selection.set(&path); }
        }
        selection
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_can_improve_the_relay_backup_while_direct_stays_primary() {
        let ms = Duration::from_millis;
        let direct = Score::new(true, ms(8));
        let relay = Score::new(false, ms(87));
        let mut open = RelayCandidates { primary: Some(direct), best_relay: Some(relay) };
        assert!(open.wants_turn(|| Some(ms(45))));
        assert!(open.wants_turn(|| Some(ms(78))));
        assert!(!open.wants_turn(|| Some(ms(82))));
        assert!(!open.wants_turn(|| Some(ms(87))));
        assert!(!open.wants_turn(|| Some(ms(100))));
        assert!(!open.wants_turn(|| None));
        open.best_relay = None;
        assert!(open.wants_turn(|| Some(ms(100))));
        assert!(!open.wants_turn(|| None));
        open.primary = Some(relay);
        assert!(open.wants_turn(|| None));
        open.primary = None;
        assert!(!open.wants_turn(|| Some(ms(45))));
    }

    #[test]
    fn initial_handshake_orders_direct_then_locally_fast_relays_without_peer_samples() {
        let policy = Policy::default();
        let relay = |s: &str| FourTuple::Relay {
            url: s.parse().unwrap(),
            endpoint_id: iroh::SecretKey::from_bytes(&[7; 32]).public(),
        };
        let direct = FourTuple::Ip {
            local: None,
            remote: "192.0.2.5:40000".parse().unwrap(),
        };
        let slow = relay("https://slow.test/");
        let fast = relay("https://fast.test/");
        let unknown = relay("https://unknown.test/");
        let rows = [("https://slow.test/", 80), ("https://fast.test/", 5)].map(|(url, ms)| {
            RelayNodeStatus {
                url: url.parse().unwrap(),
                rtt_ms: Some(ms),
                checked_at_ms: Some(unix_time_ms()),
                connected: false,
                routes: None,
            }
        });
        policy
            .local
            .send_replace(Observations::collect(&rows, &Default::default()));
        let mut paths = [unknown.clone(), slow.clone(), fast.clone(), direct.clone()];
        policy.sort_initial_paths(&mut paths);
        assert_eq!(paths, [direct, fast, slow, unknown]);
    }

    #[test]
    fn direct_bias_and_hysteresis_prevent_boundary_flapping() {
        let ms = Duration::from_millis;
        let direct = |r| Score::new(true, ms(r));
        let relay = |r| Score::new(false, ms(r));

        // On an exact tie at any RTT scale, direct always replaces relay.
        for rtt in [1, 10, 40, 200] {
            assert!(direct(rtt).replaces(relay(rtt)));
            assert!(!relay(rtt).replaces(direct(rtt)));
        }

        // At 40 ms direct, relay needs <= 30 ms to displace direct (bias + hysteresis).
        // Between 31 ms and 39 ms, neither side replaces the other (deadband).
        assert!(relay(30).replaces(direct(40)));
        for rtt in 31..=39 {
            assert!(!relay(rtt).replaces(direct(40)));
            assert!(!direct(40).replaces(relay(rtt)));
        }

        // At 200 ms direct, relative 10% bias + hysteresis applies (~163 ms threshold).
        assert!(relay(163).replaces(direct(200)));
        assert!(!relay(164).replaces(direct(200)));
        assert!(!direct(200).replaces(relay(199)));
        assert!(direct(200).replaces(relay(200)));

        // Relay-to-relay and direct-to-direct require max(5 ms, 10%) improvement.
        assert!(relay(35).replaces(relay(40)));
        assert!(!relay(36).replaces(relay(40)));
        assert!(relay(181).replaces(relay(200)));
        assert!(!relay(182).replaces(relay(200)));
        assert!(direct(180).replaces(direct(200)));
        assert!(!direct(181).replaces(direct(200)));
    }

    #[test]
    fn reports_match_canonical_nodes_and_do_not_renew_old_samples() {
        let node: Url = "https://a.example./".parse().unwrap();
        let observations = Observations::collect(
            &[RelayNodeStatus {
                url: node,
                connected: true,
                checked_at_ms: Some(100),
                rtt_ms: Some(7),
                routes: None,
            }],
            &Default::default(),
        );
        let wire = observations.report(RTT_VALIDITY_MS);
        let remote = received(wire, 800);
        let key = fingerprint("https://a.example/");
        assert_eq!(remote[&key].fresh(899), Some(Duration::from_millis(7)));
        assert_eq!(remote[&key].fresh(900), None);
        assert!(observations.report(RTT_VALIDITY_MS + 100).is_empty());
        assert!(!remote.contains_key(&fingerprint("https://b.example/")));
    }

    #[test]
    fn turn_allocation_can_start_with_different_carriers_on_the_same_host() {
        let now = unix_time_ms();
        let probes = |url: &str, ms| {
            let url = TurnEndpoint::parse(&url.parse().unwrap()).unwrap().url();
            let row = paxri_core::connection::TurnProbe {
                rtt_ms: Some(ms),
                checked_at_ms: Some(now),
                routes: None,
            };
            Observations::collect(&[], &BTreeMap::from([(url, row)]))
        };
        let policy = Policy::default();
        policy.local.send_replace(probes("turn:a.test:3478", 7));
        let local = TurnEndpoint::parse(&"turn:a.test:3478".parse().unwrap())
            .unwrap()
            .url();
        policy.update(1, received(probes("turns:b.test:443", 1).report(now), now));
        assert_eq!(policy.turn_estimate(1, &local), None);
        policy.update(1, received(probes("turns:a.test:443", 11).report(now), now));
        assert_eq!(
            policy.turn_estimate(1, &local),
            Some(Duration::from_millis(18))
        );
    }
}
