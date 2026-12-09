//! One optional auxiliary data connection per primary admission (`paxri/bulk/1`).
//!
//! A passive monitor tracks primary-connection load, high-bandwidth stream share,
//! and QUIC bottleneck signals. When enabled on both peers and a distinct physical
//! path exists (secondary local NICs, on-demand Android cellular, or cross-interface
//! TURN / Relay carriers), the gateway validates an alternate route in the background.
//! New business streams use passive load feedback; setup sends no throughput samples.
mod carrier;
mod feedback;
mod link;
mod load;
pub(super) mod monitor;
mod negotiation;
mod protocol;
mod routes;
mod scheduler;
mod state;
#[cfg(test)]
mod tests;

pub(super) use link::Lease;
use crate::gateway::telemetry::{ConnectionTelemetry, PeerNetwork, StreamMeter, TopologyReport};
use state::{FailureKind, State};

use super::NativeSession;
use crate::journal::ConnectionLog;
use iroh::Endpoint;
use paxri_core::{
    connection::RelayNodeStatus,
    network_log::{EventKind, Level},
    session::IncomingStream,
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Semaphore, mpsc, watch};

#[cfg(test)]
pub(super) use monitor::TriggerDirection as TestTriggerDirection;
#[cfg(test)]
pub(super) use protocol::DelegateReject as TestDelegateReject;

pub(in crate::gateway) const PROTOCOL: &[u8] = b"paxri/bulk/1";
pub(super) const DELEGATE: u8 = 0xf2;

const PRESSURE_TX: u8 = 1;
const PRESSURE_RX: u8 = 2;

#[cfg(target_os = "android")]
const TOTAL_SETUP_CAP: Duration = Duration::from_secs(20);
#[cfg(not(target_os = "android"))]
const TOTAL_SETUP_CAP: Duration = Duration::from_secs(16);

#[cfg(target_os = "android")]
const PREPARE_INTERFACE_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_STAGE_TIMEOUT: Duration = Duration::from_secs(4);
const HELLO_STAGE_TIMEOUT: Duration = Duration::from_secs(5);
const DIRECT_VALIDATE_TIMEOUT: Duration = Duration::from_millis(1500);
const DIRECT_PHASE_BUDGET: Duration = Duration::from_millis(3500);
const DIRECT_CANDIDATE_LIMIT: usize = 3;
const CARRIER_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const CARRIER_VALIDATE_TIMEOUT: Duration = Duration::from_millis(2000);
const DELEGATE_TIMEOUT: Duration = Duration::from_secs(3);

const RETIRE_COOLDOWN: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(30);
const LINK_LABEL: &str = "Auxiliary data connection";
const BULK_LOG_TARGET: &str = "paxri_native::gateway::bulk";

#[cfg(target_os = "android")]
type SecondaryLease = Option<crate::gateway::egress::android::SecondaryInterfaceLease>;
#[cfg(not(target_os = "android"))]
type SecondaryLease = ();

#[derive(Debug)]
struct StageError {
    stage: &'static str,
    kind: FailureKind,
    detail: anyhow::Error,
}

impl StageError {
    fn new(stage: &'static str, kind: FailureKind, detail: impl Into<anyhow::Error>) -> Self {
        Self {
            stage,
            kind,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}): {:#}",
            self.stage,
            self.kind.label(),
            self.detail
        )
    }
}

impl std::error::Error for StageError {}

#[derive(Debug)]
pub(super) struct Bulk {
    enabled: bool,
    endpoint: Endpoint,
    incoming: mpsc::Sender<IncomingStream<NativeSession>>,
    headers: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    turn: Option<crate::gateway::turn::Network>,
    direct: Option<crate::gateway::direct::DirectUdp>,
    aux_relay: Option<crate::gateway::aux_relay::AuxRelay>,
    multi_routes: crate::gateway::egress::Routes,
    allow_primary_bypass: bool,
    relay_status: watch::Receiver<Vec<RelayNodeStatus>>,
    pressure_flags: AtomicU8,
    has_live_link: AtomicBool,
    pub(super) telemetry: Arc<ConnectionTelemetry>,
    state: Mutex<State>,
}

impl Bulk {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::gateway::connections) fn new(
        enabled: bool,
        endpoint: Endpoint,
        incoming: mpsc::Sender<IncomingStream<NativeSession>>,
        headers: Arc<Semaphore>,
        budget: Arc<Semaphore>,
        turn: Option<crate::gateway::turn::Network>,
        direct: Option<crate::gateway::direct::DirectUdp>,
        aux_relay: Option<crate::gateway::aux_relay::AuxRelay>,
        multi_routes: crate::gateway::egress::Routes,
        allow_primary_bypass: bool,
        relay_status: watch::Receiver<Vec<RelayNodeStatus>>,
    ) -> Self {
        Self {
            enabled,
            endpoint,
            incoming,
            headers,
            budget,
            turn,
            direct,
            aux_relay,
            multi_routes,
            allow_primary_bypass,
            relay_status,
            pressure_flags: AtomicU8::new(0),
            has_live_link: AtomicBool::new(false),
            telemetry: Arc::default(),
            state: Default::default(),
        }
    }

    pub(in crate::gateway::connections) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(in crate::gateway::connections) fn is_supported(&self) -> bool {
        self.telemetry.peer_network.borrow().bulk_supported
    }

    /// Unknown reports retain compatibility with peers without topology telemetry.
    pub(super) fn peer_can_prepare(&self) -> bool {
        self.telemetry.peer_network.borrow().secondary_possible()
    }

    pub(super) fn can_monitor(&self) -> bool {
        let peer = *self.telemetry.peer_network.borrow();
        peer.bulk_supported
            && (self.multi_routes.topology().snapshot().report().secondary_possible
                || peer.secondary_possible()
                || self.has_live_link.load(Ordering::Acquire))
    }

    pub(in crate::gateway::connections) fn update_peer_network(
        &self, supported: bool, report: Option<TopologyReport>, journal: &ConnectionLog,
    ) {
        let next = PeerNetwork {
            bulk_supported: self.enabled && supported,
            topology: report,
        };
        let previous = *self.telemetry.peer_network.borrow();
        if previous == next { return; }
        // Only newly available bindings can accelerate a missing-candidate retry.
        // A peer releasing its own cellular request is not such an event.
        if next.bulk_supported
            && report.is_some_and(|new| new.secondary_possible
                && previous.topology.is_none_or(|old| !old.secondary_possible || old.binding_epoch != new.binding_epoch))
        {
            self.on_peer_secondary_available(journal);
        }
        self.telemetry.peer_network.send_replace(next);
    }

    pub(in crate::gateway::connections) fn register_primary_stream(
        &self,
        priority: i32,
    ) -> Arc<StreamMeter> {
        self.telemetry.traffic.register(priority)
    }

    pub(in crate::gateway::connections) fn wake_monitor(&self) {
        self.telemetry.traffic.wake();
    }

    pub(super) fn set_pressure(&self, tx: bool, rx: bool) {
        let flags = (if tx { PRESSURE_TX } else { 0 }) | (if rx { PRESSURE_RX } else { 0 });
        self.pressure_flags.store(flags, Ordering::Relaxed);
    }

    pub(in crate::gateway::connections) fn tx_pressured(&self) -> bool {
        self.pressure_flags.load(Ordering::Relaxed) & PRESSURE_TX != 0
    }

    pub(in crate::gateway::connections) fn rx_pressured(&self) -> bool {
        self.pressure_flags.load(Ordering::Relaxed) & PRESSURE_RX != 0
    }

    pub(super) fn log_event(
        &self,
        journal: &ConnectionLog,
        kind: EventKind,
        level: Level,
        message: String,
    ) {
        match level {
            Level::Warn => log::warn!(target: BULK_LOG_TARGET, "{message}"),
            Level::Info => log::info!(target: BULK_LOG_TARGET, "{message}"),
            Level::Debug => log::debug!(target: BULK_LOG_TARGET, "{message}"),
        }
        journal.write(kind, level, message);
    }
}
