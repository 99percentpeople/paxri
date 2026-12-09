//! Passive triggers, delegated setup, and bounded preparation tasks.
use super::super::NativeSession;
use super::monitor::{
    DirectionalPressure, PressureTracker, TriggerDirection, TriggerSignal,
    evaluate_window_with_baseline,
};
use super::protocol::{DelegateReject, DelegateReply, DelegateRequest, read_frame, write_frame};
use super::state::{FailureKind, PhaseGuard};
use super::{BULK_LOG_TARGET, DELEGATE, DELEGATE_TIMEOUT, StageError, TOTAL_SETUP_CAP};
use crate::gateway::telemetry::{MONITOR_INTERVAL, Sampler};
use iroh::endpoint::{RecvStream, SendStream};
use paxri_core::network_log::{EventKind, Level};
use tokio::{
    io::AsyncWriteExt,
    sync::watch,
    time::{Instant, timeout},
};

impl NativeSession {
    /// Passive background monitor that observes primary-path load, high-bandwidth task share,
    /// and QUIC link bottlenecks, and brings up an auxiliary alternate path asynchronously.
    /// Only spawned when `network.allow_multi_interface` is enabled locally.
    pub(in crate::gateway::connections) fn spawn_bulk_monitor(&self) {
        if !self.bulk.is_enabled() {
            return;
        }
        let session = self.clone();
        tokio::spawn(async move {
            let mut support_rx = session.bulk.supported.subscribe();
            let mut route_changes = session.bulk.multi_routes.changes();
            #[cfg(target_os = "android")]
            let mut android_changes = crate::gateway::egress::android::changes();

            loop {
                // Sleep completely with zero 500 ms polling until the peer also supports bulk paths.
                if !*support_rx.borrow_and_update() {
                    tokio::select! {
                        _ = session.conn.closed() => return,
                        _ = session.bulk.incoming.closed() => return,
                        res = support_rx.wait_for(|s| *s) => if res.is_err() { return; },
                    }
                }

                tokio::select! {
                    _ = session.conn.closed() => return,
                    _ = session.bulk.incoming.closed() => return,
                    _ = crate::gateway::egress::Routes::changed(&mut route_changes) => {
                        session.bulk.on_topology_changed(&session.journal);
                        continue;
                    }
                    _ = async {
                        #[cfg(target_os = "android")]
                        { let _ = android_changes.changed().await; }
                        #[cfg(not(target_os = "android"))]
                        { std::future::pending::<()>().await; }
                    } => {
                        session.bulk.on_topology_changed(&session.journal);
                        continue;
                    }
                    _ = session.bulk.telemetry.traffic.wait_for_eligible() => {}
                }

                let mut sampler = Sampler::new(&session.bulk.telemetry, &session.conn);
                let mut pressure = PressureTracker::default();
                let mut directional = DirectionalPressure::default();
                let mut idle_ticks: u8 = 0;
                let mut interval = tokio::time::interval(MONITOR_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                interval.tick().await;

                loop {
                    tokio::select! {
                        _ = session.conn.closed() => return,
                        _ = session.bulk.incoming.closed() => return,
                        res = support_rx.changed() => {
                            if res.is_err() { return; }
                            if !*support_rx.borrow_and_update() {
                                session.bulk.set_pressure(false, false);
                                break;
                            }
                            continue;
                        }
                        _ = crate::gateway::egress::Routes::changed(&mut route_changes) => {
                            session.bulk.on_topology_changed(&session.journal);
                            continue;
                        }
                        _ = async {
                            #[cfg(target_os = "android")]
                            { let _ = android_changes.changed().await; }
                            #[cfg(not(target_os = "android"))]
                            { std::future::pending::<()>().await; }
                        } => {
                            session.bulk.on_topology_changed(&session.journal);
                            continue;
                        }
                        _ = interval.tick() => {}
                    }
                    let window = sampler.sample(&session.bulk.telemetry, &session.conn);
                    let streams = window.streams;
                    if let Some((prev, cur)) = window.paths {
                        let rx_base = directional.rx_baseline_for(cur.path_id);
                        let assessment = evaluate_window_with_baseline(
                            &prev,
                            &cur,
                            streams,
                            window.elapsed,
                            rx_base,
                        );
                        let (tx_p, rx_p) = directional.update(&cur, assessment);
                        session.bulk.set_pressure(tx_p, rx_p);
                        // A single-interface receiver can delegate to a multihomed sender.
                        // Physical eligibility is checked before setup, and refusals back off.
                        if let Some(trigger) = pressure.observe(assessment, true)
                            && session.bulk.live().is_none()
                            && session.bulk.is_supported()
                        {
                            session.handle_monitor_trigger(trigger);
                        }
                    } else {
                        session.bulk.set_pressure(false, false);
                        directional.reset();
                        pressure.reset();
                    }

                    if !streams.has_eligible_open && streams.total_tx == 0 && streams.total_rx == 0
                    {
                        idle_ticks = idle_ticks.saturating_add(1);
                        if idle_ticks >= 2 {
                            session.bulk.set_pressure(false, false);
                            break;
                        }
                    } else {
                        idle_ticks = 0;
                    }
                }
            }
        });
    }

    pub(super) fn handle_monitor_trigger(&self, trigger: TriggerSignal) {
        let session = self.clone();
        tokio::spawn(async move {
            if !session.bulk.is_supported() {
                return;
            }
            let Some((_, primary_id)) = session.bulk.selected(&session.conn) else {
                return;
            };
            let alt_ifs = session.bulk.secondary_interfaces(primary_id.local_if());
            let can_wake = session.bulk.can_wake_secondary(primary_id.local_if());
            // Only a peer with an eligible second physical interface initiates setup.
            // Different IP aliases on a single NIC are not independent capacity.
            if alt_ifs.is_empty() && !can_wake {
                session.request_delegated_prepare(trigger).await;
                return;
            }

            let Ok((attempt_id, cancel_rx)) = session.bulk.begin_outgoing() else {
                return;
            };
            session
                .run_outgoing_attempt(attempt_id, cancel_rx, trigger)
                .await;
        });
    }

    pub(super) async fn request_delegated_prepare(&self, trigger: TriggerSignal) {
        let Ok((attempt_id, mut cancel_rx)) = self.bulk.begin_delegating() else {
            return;
        };
        let mut guard = PhaseGuard::new(self.bulk.clone(), attempt_id, false);
        let deadline = Instant::now() + TOTAL_SETUP_CAP;
        let observed_bps = match trigger.direction {
            TriggerDirection::Tx => trigger.tx_goodput_bps.unwrap_or(0),
            TriggerDirection::Rx => trigger.rx_goodput_bps.unwrap_or(0),
        };
        let peer_direction = match trigger.direction {
            TriggerDirection::Tx => TriggerDirection::Rx,
            TriggerDirection::Rx => TriggerDirection::Tx,
        };
        let req = DelegateRequest {
            peer_direction,
            observed_bps,
        };
        let result = tokio::select! {
            biased;
            _ = self.conn.closed() => return,
            _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                guard.set_failure(FailureKind::Preempted);
                return;
            }
            result = timeout(DELEGATE_TIMEOUT, async {
                let (mut tx, mut rx) = self.conn.open_bi().await?;
                let _ = tx.set_priority(super::super::CONTROL_PRIORITY);
                tx.write_u8(DELEGATE).await?;
                write_frame(&mut tx, &req).await?;
                tx.finish()?;
                read_frame::<DelegateReply>(&mut rx).await
            }) => result,
        };
        match result {
            Ok(Ok(reply)) if reply.accepted => {
                self.bulk.log_event(
                    &self.journal,
                    EventKind::Connection,
                    Level::Info,
                    format!(
                        "Auxiliary: delegated {:?} trigger ({} KiB/s) to multihomed peer",
                        trigger.direction,
                        observed_bps / 1024
                    ),
                );
                // Hold the slot until the requested inbound setup takes over. A monitor
                // tick cannot send another delegation while the peer wakes its interface.
                tokio::select! {
                    biased;
                    _ = self.conn.closed() => {}
                    _ = cancel_rx.wait_for(|cancelled| *cancelled) => {
                        guard.set_failure(FailureKind::Preempted);
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        log::debug!(target: BULK_LOG_TARGET, "delegated auxiliary setup did not arrive");
                    }
                }
            }
            Ok(Ok(reply)) => {
                let reason = reply.reason.unwrap_or(DelegateReject::NoSecondaryInterface);
                if matches!(
                    reason,
                    DelegateReject::NoSecondaryInterface | DelegateReject::Disabled
                ) {
                    guard.set_failure(FailureKind::NoSecondaryInterface);
                }
                self.bulk.log_event(
                    &self.journal,
                    EventKind::Connection,
                    Level::Debug,
                    format!("Auxiliary: peer declined delegation ({reason:?})"),
                );
            }
            Ok(Err(err)) => {
                log::debug!(target: BULK_LOG_TARGET, "auxiliary delegate failed: {err:#}");
            }
            Err(_) => {
                log::debug!(target: BULK_LOG_TARGET, "auxiliary delegate timed out");
            }
        }
    }

    pub(in crate::gateway::connections) async fn serve_bulk_delegate(
        &self,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) {
        let _ = tx.set_priority(super::super::CONTROL_PRIORITY);
        let reply = async {
            let req: DelegateRequest =
                timeout(DELEGATE_TIMEOUT, read_frame(&mut rx)).await??;
            if !self.bulk.is_enabled() || !self.bulk.is_supported() {
                return Ok::<_, anyhow::Error>(DelegateReply::reject(DelegateReject::Disabled));
            }
            let Some((_, primary_id)) = self.bulk.selected(&self.conn) else {
                return Ok(DelegateReply::reject(DelegateReject::NoSecondaryInterface));
            };
            let alt_ifs = self.bulk.secondary_interfaces(primary_id.local_if());
            let can_wake = self.bulk.can_wake_secondary(primary_id.local_if());
            if alt_ifs.is_empty() && !can_wake {
                return Ok(DelegateReply::reject(DelegateReject::NoSecondaryInterface));
            }
            match self.bulk.begin_outgoing() {
                Ok((attempt_id, cancel_rx)) => {
                    let trigger = TriggerSignal {
                        direction: req.peer_direction,
                        tx_goodput_bps: (req.peer_direction == TriggerDirection::Tx
                            && req.observed_bps > 0)
                            .then_some(req.observed_bps),
                        rx_goodput_bps: (req.peer_direction == TriggerDirection::Rx
                            && req.observed_bps > 0)
                            .then_some(req.observed_bps),
                    };
                    self.bulk.log_event(
                        &self.journal,
                        EventKind::Connection,
                        Level::Info,
                        format!(
                            "Auxiliary: accepted peer delegation for {:?} ({} KiB/s, alt_ifs={}, can_wake={can_wake})",
                            req.peer_direction,
                            req.observed_bps / 1024,
                            alt_ifs.len()
                        ),
                    );
                    let session = self.clone();
                    tokio::spawn(async move {
                        session
                            .run_outgoing_attempt(attempt_id, cancel_rx, trigger)
                            .await;
                    });
                    Ok(DelegateReply::accept())
                }
                Err(reject) => Ok(DelegateReply::reject(reject)),
            }
        }
        .await;
        if let Ok(reply) = reply {
            let _ = write_frame(&mut tx, &reply).await;
            let _ = tx.finish();
        }
    }

    pub(super) async fn run_outgoing_attempt(
        &self,
        attempt_id: u64,
        mut cancel_rx: watch::Receiver<bool>,
        trigger: TriggerSignal,
    ) {
        let mut guard = PhaseGuard::new(self.bulk.clone(), attempt_id, false);
        let started = Instant::now();

        let outcome = timeout(TOTAL_SETUP_CAP, async {
            tokio::select! {
                biased;
                _ = self.conn.closed() => Err(StageError::new(
                    "primary_closed",
                    FailureKind::TransientTimeout,
                    anyhow::anyhow!("primary connection closed"),
                )),
                _ = cancel_rx.wait_for(|cancelled| *cancelled) => Err(StageError::new(
                    "arbitration",
                    FailureKind::Preempted,
                    anyhow::anyhow!("preempted by winning peer inbound attempt"),
                )),
                res = self.prepare_auxiliary(attempt_id, trigger) => res,
            }
        })
        .await;

        match outcome {
            Ok(Ok(())) => {
                guard.disarm();
                self.bulk.log_event(
                    &self.journal,
                    EventKind::Route,
                    Level::Info,
                    format!("Auxiliary: ready in {} ms", started.elapsed().as_millis(),),
                );
            }
            Ok(Err(err)) => {
                guard.set_failure(err.kind);
                let level = if err.kind == FailureKind::Preempted {
                    Level::Debug
                } else {
                    Level::Info
                };
                self.bulk.log_event(
                    &self.journal,
                    EventKind::Connection,
                    level,
                    format!(
                        "Auxiliary setup ended after {} ms: {err}",
                        started.elapsed().as_millis()
                    ),
                );
            }
            Err(_) => {
                guard.set_failure(FailureKind::TransientTimeout);
                self.bulk.log_event(
                    &self.journal,
                    EventKind::Connection,
                    Level::Warn,
                    format!(
                        "Auxiliary setup hit total cap ({} s)",
                        TOTAL_SETUP_CAP.as_secs()
                    ),
                );
            }
        }
    }
}
