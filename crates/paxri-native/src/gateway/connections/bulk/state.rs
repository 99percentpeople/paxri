//! Admission-scoped setup ownership, arbitration, and retry backoff.
use super::link::Link;
use super::protocol::DelegateReject;
use super::{Bulk, RETIRE_COOLDOWN, SecondaryLease};
use crate::journal::ConnectionLog;
use anyhow::Result;
use iroh::EndpointId;
use paxri_core::network_log::{EventKind, Level};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailureKind {
    /// Yielded setup ownership to an inbound attempt: no cooldown.
    Preempted,
    /// Temporary network, handshake, or path-validation timeout.
    TransientTimeout,
    /// No second physical interface is currently ready (e.g. Android cellular unavailable).
    NoSecondaryInterface,
    /// No distinct candidate path could be formed for the current topology.
    NoCandidates,
    /// Primary and auxiliary converged onto the same physical route during setup.
    PathsConverged,
}

impl FailureKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Preempted => "preempted",
            Self::TransientTimeout => "transient_timeout",
            Self::NoSecondaryInterface => "no_secondary_interface",
            Self::NoCandidates => "no_candidates",
            Self::PathsConverged => "paths_converged",
        }
    }

    pub(super) fn cooldown(self, streak: u32) -> Duration {
        match self {
            Self::Preempted => Duration::ZERO,
            Self::TransientTimeout => match streak {
                0 | 1 => Duration::from_secs(10),
                2 => Duration::from_secs(20),
                3 => Duration::from_secs(40),
                _ => Duration::from_secs(60),
            },
            Self::NoSecondaryInterface => match streak {
                0 | 1 => Duration::from_secs(30),
                2 => Duration::from_secs(60),
                3 => Duration::from_secs(180),
                _ => Duration::from_secs(300),
            },
            Self::NoCandidates => match streak {
                0 | 1 => Duration::from_secs(30),
                2 => Duration::from_secs(60),
                _ => Duration::from_secs(120),
            },
            Self::PathsConverged => Duration::from_secs(30),
        }
    }

    pub(super) fn clears_on_topology_change(self) -> bool {
        matches!(self, Self::NoSecondaryInterface | Self::NoCandidates)
    }
}

#[derive(Debug)]
pub(super) enum Phase {
    Idle,
    Delegating {
        attempt_id: u64,
        cancel: watch::Sender<bool>,
    },
    PreparingOutgoing {
        attempt_id: u64,
        cancel: watch::Sender<bool>,
    },
    AcceptingInbound {
        attempt_id: u64,
    },
    Active(Arc<Link>),
}

impl Phase {
    pub(super) fn attempt_id(&self) -> Option<u64> {
        match self {
            Self::Delegating { attempt_id, .. }
            | Self::PreparingOutgoing { attempt_id, .. }
            | Self::AcceptingInbound { attempt_id, .. } => Some(*attempt_id),
            Self::Idle | Self::Active(_) => None,
        }
    }
}

type Topology = BTreeSet<(u64, Vec<IpAddr>, Vec<IpAddr>)>;

#[derive(Debug)]
pub(super) struct State {
    pub(super) phase: Phase,
    pub(super) next_attempt: u64,
    pub(super) cooldown_until: Option<Instant>,
    pub(super) cooldown_kind: Option<FailureKind>,
    pub(super) consecutive_failures: u32,
    pub(super) cooldown_topology: Topology,
    pub(super) inbound_cooldown_until: Option<Instant>,
    pub(super) inbound_cooldown_kind: Option<FailureKind>,
    pub(super) inbound_cooldown_topology: Topology,
    pub(super) retired_at: Option<Instant>,
    // Fair exploration per physical interface, independent of failure-cache expiry.
    pub(super) direct_cursors: BTreeMap<u64, usize>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            next_attempt: 1,
            cooldown_until: None,
            cooldown_kind: None,
            consecutive_failures: 0,
            cooldown_topology: Default::default(),
            inbound_cooldown_until: None,
            inbound_cooldown_kind: None,
            inbound_cooldown_topology: Default::default(),
            retired_at: None,
            direct_cursors: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InboundReject {
    AlreadyActive,
    InboundBusy,
    SimultaneousLost,
    CoolingDown,
}

impl InboundReject {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::AlreadyActive => "auxiliary connection already active",
            Self::InboundBusy => "inbound auxiliary attempt already active",
            Self::SimultaneousLost => "simultaneous auxiliary path",
            Self::CoolingDown => "auxiliary setup cooling down",
        }
    }
}

pub(super) struct PhaseGuard {
    bulk: Arc<Bulk>,
    attempt_id: u64,
    is_inbound: bool,
    committed: bool,
    outcome: Option<FailureKind>,
}

impl PhaseGuard {
    pub(super) fn new(bulk: Arc<Bulk>, attempt_id: u64, is_inbound: bool) -> Self {
        Self {
            bulk,
            attempt_id,
            is_inbound,
            committed: false,
            outcome: None,
        }
    }

    pub(super) fn set_failure(&mut self, kind: FailureKind) {
        self.outcome = Some(kind);
    }

    pub(super) fn disarm(&mut self) {
        self.committed = true;
    }
}

impl Drop for PhaseGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let kind = self.outcome.unwrap_or(FailureKind::TransientTimeout);
        self.bulk
            .finish_attempt_failed(self.attempt_id, self.is_inbound, kind);
    }
}

impl Bulk {
    pub(super) fn next_direct_cursor(&self, interface_id: u64) -> usize {
        let snapshot = self.multi_routes.topology().snapshot();
        let mut state = self.state.lock().expect("bulk path");
        // Bound cursor storage to the current interfaces; arbitration attempt IDs
        // cannot provide independent progress when several interfaces alternate.
        state.direct_cursors.retain(|id, _| {
            snapshot.physical.iter().any(|interface| interface.network.id == *id)
        });
        if !snapshot.physical.iter().any(|interface| interface.network.id == interface_id) {
            return 0;
        }
        let cursor = state.direct_cursors.entry(interface_id).or_default();
        let start = *cursor;
        *cursor = cursor.wrapping_add(1);
        start
    }

    #[cfg(test)]
    pub(super) fn is_accepting_inbound(&self) -> bool {
        matches!(
            self.state.lock().expect("bulk path").phase,
            Phase::AcceptingInbound { .. }
        )
    }
    fn can_attempt_locked(state: &State, now: Instant) -> bool {
        if state.cooldown_until.is_some_and(|until| now < until) {
            return false;
        }
        if state
            .retired_at
            .is_some_and(|at| now.saturating_duration_since(at) < RETIRE_COOLDOWN)
        {
            return false;
        }
        true
    }

    pub(super) fn begin_outgoing(&self) -> Result<(u64, watch::Receiver<bool>), DelegateReject> {
        self.begin_local_attempt(false)
    }

    pub(super) fn begin_delegating(&self) -> Result<(u64, watch::Receiver<bool>), DelegateReject> {
        self.begin_local_attempt(true)
    }

    fn begin_local_attempt(
        &self,
        delegated: bool,
    ) -> Result<(u64, watch::Receiver<bool>), DelegateReject> {
        let now = Instant::now();
        let mut state = self.state.lock().expect("bulk path");
        if let Phase::Active(link) = &state.phase {
            if link.conn.close_reason().is_none() {
                return Err(DelegateReject::AlreadyActive);
            }
            state.phase = Phase::Idle;
            state.retired_at = Some(now);
            self.has_live_link.store(false, Ordering::Release);
        }
        match &state.phase {
            Phase::Delegating { .. }
            | Phase::PreparingOutgoing { .. }
            | Phase::AcceptingInbound { .. } => {
                return Err(DelegateReject::Busy);
            }
            Phase::Active(_) => return Err(DelegateReject::AlreadyActive),
            Phase::Idle => {}
        }
        if !Self::can_attempt_locked(&state, now) {
            return Err(DelegateReject::CoolingDown);
        }
        let attempt_id = state.next_attempt;
        state.next_attempt = state.next_attempt.wrapping_add(1).max(1);
        let (tx, rx) = watch::channel(false);
        state.phase = if delegated {
            Phase::Delegating {
                attempt_id,
                cancel: tx,
            }
        } else {
            Phase::PreparingOutgoing {
                attempt_id,
                cancel: tx,
            }
        };
        Ok((attempt_id, rx))
    }

    pub(super) fn begin_inbound(
        &self,
        peer: EndpointId,
        journal: &ConnectionLog,
    ) -> Result<(u64, SecondaryLease), InboundReject> {
        let now = Instant::now();
        let mut state = self.state.lock().expect("bulk path");
        if let Phase::Active(link) = &state.phase {
            if link.conn.close_reason().is_none() {
                return Err(InboundReject::AlreadyActive);
            }
            state.phase = Phase::Idle;
            state.retired_at = Some(now);
            self.has_live_link.store(false, Ordering::Release);
        }
        #[cfg_attr(not(target_os = "android"), allow(unused_mut))]
        let mut handoff_lease: SecondaryLease = {
            #[cfg(target_os = "android")]
            {
                None
            }
            #[cfg(not(target_os = "android"))]
            {
                ()
            }
        };
        match &state.phase {
            Phase::Active(_) => return Err(InboundReject::AlreadyActive),
            Phase::AcceptingInbound { .. } => return Err(InboundReject::InboundBusy),
            Phase::Delegating { cancel, .. } => {
                // The peer is fulfilling our delegation. Its inbound setup owns the slot
                // regardless of endpoint ordering or a reply still in flight.
                let _ = cancel.send(true);
            }
            Phase::PreparingOutgoing { cancel, .. } => {
                if self.endpoint.id() < peer {
                    self.log_event(
                        journal,
                        EventKind::Connection,
                        Level::Info,
                        "Auxiliary race: local outgoing kept priority over simultaneous inbound"
                            .into(),
                    );
                    return Err(InboundReject::SimultaneousLost);
                }
                // Larger EndpointId yields to peer's inbound attempt and preserves any active
                // Android cellular demand across the handoff before cancelling outgoing.
                #[cfg(target_os = "android")]
                if crate::gateway::egress::android::has_active_demand() {
                    handoff_lease =
                        Some(crate::gateway::egress::android::acquire_secondary_interface());
                }
                let _ = cancel.send(true);
                self.log_event(
                    journal,
                    EventKind::Connection,
                    Level::Info,
                    "Auxiliary race: yielding local outgoing to peer inbound attempt".into(),
                );
            }
            Phase::Idle => {
                if state
                    .inbound_cooldown_until
                    .is_some_and(|until| now < until)
                    || state
                        .retired_at
                        .is_some_and(|at| now.saturating_duration_since(at) < RETIRE_COOLDOWN)
                {
                    return Err(InboundReject::CoolingDown);
                }
            }
        }
        let attempt_id = state.next_attempt;
        state.next_attempt = state.next_attempt.wrapping_add(1).max(1);
        state.phase = Phase::AcceptingInbound { attempt_id };
        Ok((attempt_id, handoff_lease))
    }

    pub(super) fn finish_attempt_failed(
        &self,
        attempt_id: u64,
        is_inbound: bool,
        kind: FailureKind,
    ) {
        let now = Instant::now();
        let topology = self.topology();
        let mut state = self.state.lock().expect("bulk path");
        if state.phase.attempt_id() != Some(attempt_id) {
            return;
        }
        // The owner alone may end setup or change backoff. Dropping a cancelled/stale
        // task must not clear a newer attempt's ownership or cooldown.
        state.phase = Phase::Idle;
        if kind == FailureKind::Preempted {
            return;
        }
        if is_inbound {
            let cooldown = kind.cooldown(1);
            if !cooldown.is_zero() {
                state.inbound_cooldown_until = Some(now + cooldown);
                state.inbound_cooldown_kind = Some(kind);
                state.inbound_cooldown_topology = topology;
            }
        } else {
            if state.cooldown_kind == Some(kind) {
                state.consecutive_failures = state.consecutive_failures.saturating_add(1);
            } else {
                state.consecutive_failures = 1;
            }
            let cooldown = kind.cooldown(state.consecutive_failures);
            state.cooldown_kind = Some(kind);
            state.cooldown_topology = topology;
            state.cooldown_until = (!cooldown.is_zero()).then_some(now + cooldown);
        }
    }

    pub(super) fn on_peer_secondary_available(&self, journal: &ConnectionLog) {
        let cleared = {
            let mut state = self.state.lock().expect("bulk path");
            if state.cooldown_kind.is_some_and(FailureKind::clears_on_topology_change) {
                state.cooldown_until = None;
                state.cooldown_kind = None;
                state.consecutive_failures = 0;
                state.cooldown_topology.clear();
                true
            } else {
                false
            }
        };
        if cleared {
            self.log_event(journal, EventKind::Connection, Level::Debug,
                "Auxiliary: peer has a new usable network; cleared candidate cooldown".into());
        }
    }

    /// Binding properties only: default-role changes and interface removals cannot
    /// make a failed candidate useful. In particular, releasing our own cellular
    /// request must not clear the cooldown it just established.
    fn topology(&self) -> Topology {
        self.multi_routes.topology().snapshot().physical.iter()
            .map(|interface| {
                let network = &interface.network;
                (network.id, network.addresses.clone(), network.dns.clone())
            })
            .collect()
    }

    pub(super) fn on_topology_changed(&self, journal: &ConnectionLog) {
        let topology = self.topology();
        let cleared = {
            let mut state = self.state.lock().expect("bulk path");
            let mut changed = false;
            if state
                .cooldown_kind
                .is_some_and(FailureKind::clears_on_topology_change)
                && !topology.is_subset(&state.cooldown_topology)
            {
                state.cooldown_until = None;
                state.cooldown_kind = None;
                state.consecutive_failures = 0;
                state.cooldown_topology.clear();
                changed = true;
            }
            if state
                .inbound_cooldown_kind
                .is_some_and(FailureKind::clears_on_topology_change)
                && !topology.is_subset(&state.inbound_cooldown_topology)
            {
                state.inbound_cooldown_until = None;
                state.inbound_cooldown_kind = None;
                state.inbound_cooldown_topology.clear();
                changed = true;
            }
            changed
        };
        if cleared {
            self.log_event(
                journal,
                EventKind::Connection,
                Level::Debug,
                "Auxiliary: new usable interface binding cleared candidate cooldown".into(),
            );
            self.wake_monitor();
        }
    }

}
