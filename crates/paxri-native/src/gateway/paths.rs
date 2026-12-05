//! Measurements used to rank validated paths on the admitted primary connection.
mod stability;
use stability::{Challenge, Sample};
use super::{direct, turn};
use iroh::{
    Endpoint, RelayUrl, TransportAddr,
    endpoint::{
        Connection, PathList,
        transports::{FourTuple, PathSelection, PathSelectionContext, PathSelector},
    },
};
use paxri_config::{Url, nodes::TurnEndpoint, relay_url_key};
use paxri_core::connection::{PathKind, RelayNodeStatus, TurnProbes, unix_time_ms};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const MAX_AGE_MS: i64 = 600_000;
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
        (1..=MAX_AGE_MS)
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
                && i64::from(ttl) <= MAX_AGE_MS)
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
                    expires: checked?.saturating_add(MAX_AGE_MS),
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
    turn: Option<turn::Network>,
    challenges: Arc<Mutex<BTreeMap<usize, Option<Challenge>>>>,
}

impl Policy {
    pub(super) fn new(turn: Option<turn::Network>) -> Self {
        Self {
            turn,
            ..Self::default()
        }
    }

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

    fn score(
        &self,
        addr: &TransportAddr,
        rtt: Duration,
        local: &Observations,
        peer: Option<&PeerLegs>,
        now: i64,
    ) -> Score {
        let keys = match addr {
            TransportAddr::Relay(url) => {
                let key = fingerprint(relay_url_key(url).as_str());
                Some((key.clone(), Some(key)))
            }
            TransportAddr::Custom(a) => self.turn.as_ref().and_then(|n| n.measurement_keys(a)),
            _ => None,
        };
        let local_rtt = keys.as_ref().and_then(|(key, _)| local.leg(key, now));
        let peer_rtt = keys
            .as_ref()
            .and_then(|(_, key)| peer?.get(key.as_ref()?)?.fresh(now));
        Score::new(kind(addr) == PathKind::Direct, rtt, local_rtt, peer_rtt)
    }

    pub(super) fn relay_candidates(&self, id: usize, paths: &PathList<'_>) -> RelayCandidates {
        let now = unix_time_ms();
        let local = self.local.borrow();
        let remote = self.remote.read().expect("peer leg measurements");
        let peer = remote.get(&id);
        let mut candidates = RelayCandidates::default();
        for path in paths.iter() {
            let score = self.score(path.remote_addr(), path.rtt(), &local, peer, now);
            if path.is_selected() {
                candidates.primary = Some(score);
            }
            if score.relay && candidates.best_relay.is_none_or(|old| score < old) {
                candidates.best_relay = Some(score);
            }
        }
        candidates
    }

    pub(super) async fn recheck(&self, endpoint: &Endpoint, conn: &Connection, attempt: usize) {
        let now = unix_time_ms();
        let paths = conn.paths();
        let open = self.relay_candidates(conn.stable_id(), &paths);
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
                        .any(|p| matches!(p.remote_addr(), TransportAddr::Relay(r) if relay_url_key(r) == relay_url_key(url)))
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
        for path in paths.iter() {
            endpoint
                .probe_connection_path(conn, path.remote_addr().clone())
                .await;
        }
        // A lone PING on an idle backup may wait for the peer's delayed-ACK
        // timer. Give it a second packet to acknowledge, as on a busy path.
        if paths.iter().any(|p| !p.is_selected()) {
            tokio::time::sleep(Duration::from_millis(2)).await;
            for path in paths.iter().filter(|p| !p.is_selected()) {
                endpoint
                    .probe_connection_path(conn, path.remote_addr().clone())
                    .await;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Score {
    fallback: bool,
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
        self.primary.is_none_or(|old| old.fallback || sum + MARGIN <= old.cost)
            || (self.primary.is_some_and(|old| !old.relay)
                && self.best_relay.is_none_or(|old| old.fallback || sum < old.cost))
    }

    pub(super) fn wants_turn(&self, estimate: impl FnOnce() -> Option<Duration>) -> bool {
        self.primary.is_some_and(|old| {
            old.relay || estimate().is_some_and(|sum| self.worth_probing(sum))
        })
    }
}

impl Score {
    fn new(direct: bool, rtt: Duration, local: Option<Duration>, peer: Option<Duration>) -> Self {
        if direct {
            return Self {
                fallback: false,
                cost: rtt,
                relay: false,
            };
        }
        match local.zip(peer) {
            Some((a, b)) => Self {
                fallback: false,
                cost: rtt.max(a + b),
                relay: true,
            },
            None => Self {
                fallback: true,
                cost: local.unwrap_or(rtt),
                relay: true,
            },
        }
    }

    fn replaces(self, old: Self) -> bool {
        if self.fallback != old.fallback {
            return !self.fallback;
        }
        // Prefer direct on a tie or near tie, even when a relay was selected first.
        if !self.relay && old.relay {
            return old.cost + MARGIN > self.cost;
        }
        self.cost + MARGIN <= old.cost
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
        let now = unix_time_ms();
        let local = self.local.borrow();
        let peers = self.remote.read().expect("peer leg measurements");
        let mut direct = None;
        let mut relay = None;
        let mut current = None;
        for path in ctx.paths() {
            let Some(stats) = path.stats() else { continue };
            let tuple = path.network_path();
            let addr: TransportAddr = tuple.remote().into();
            let peer = path.connection_id().and_then(|id| peers.get(&id));
            let score = self.score(&addr, stats.rtt, &local, peer, now);
            log::trace!(
                "QUIC path {addr}: RTT {:?}, selection cost {:?}, fallback {}",
                stats.rtt,
                score.cost,
                score.fallback
            );
            let sample = Sample {
                acks: stats.frame_rx.acks.saturating_add(stats.frame_rx.path_acks),
                stream_frames: stats.frame_rx.stream.saturating_add(stats.frame_tx.stream),
                quiet_cost: if ctx.current() == Some(tuple) {
                    self.score(&addr, stats.min_rtt, &local, peer, now).cost
                } else { score.cost },
                rtt: stats.rtt,
                bytes: stats.udp_tx.bytes.saturating_add(stats.udp_rx.bytes),
            };
            if ctx.current() == Some(tuple) && current.as_ref().is_none_or(|(s, _, _)| score < *s) {
                current = Some((score, sample, path.connection_id()));
            }
            let best = if score.relay { &mut relay } else { &mut direct };
            if best.as_ref().is_none_or(|(s, _, _)| score < *s) {
                *best = Some((score, path, sample));
            }
        }
        let best = match (direct, relay) {
            (Some(d), Some(r)) => Some(if r.0.replaces(d.0) { r } else { d }),
            (d, r) => d.or(r),
        };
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
        let direct = Score::new(true, ms(8), None, None);
        let relay = Score::new(false, ms(87), Some(ms(35)), Some(ms(40)));
        let mut open = RelayCandidates { primary: Some(direct), best_relay: Some(relay) };
        assert!(open.wants_turn(|| Some(ms(45))));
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
    fn a_relay_needs_two_fresh_legs_and_a_working_path_to_displace_direct() {
        let ms = Duration::from_millis;
        let direct = Score::new(true, ms(60), None, None);
        let relay = |a: Option<u64>, b: Option<u64>, path| {
            Score::new(false, ms(path), a.map(ms), b.map(ms))
        };
        assert!(!relay(Some(1), None, 6).replaces(direct));
        assert!(!relay(Some(1), Some(80), 6).replaces(direct));
        assert!(!relay(Some(1), Some(8), 72).replaces(direct));
        assert!(!relay(Some(20), Some(36), 30).replaces(direct));
        assert!(relay(Some(20), Some(35), 30).replaces(direct));
        assert!(direct.replaces(relay(Some(20), Some(36), 30)));
        let first = relay(Some(1), None, 30);
        assert!(first.replaces(relay(Some(20), None, 20)));
        assert!(direct.replaces(first));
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
        let wire = observations.report(MAX_AGE_MS);
        let remote = received(wire, 800);
        let key = fingerprint("https://a.example/");
        assert_eq!(remote[&key].fresh(899), Some(Duration::from_millis(7)));
        assert_eq!(remote[&key].fresh(900), None);
        assert!(observations.report(MAX_AGE_MS + 100).is_empty());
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
