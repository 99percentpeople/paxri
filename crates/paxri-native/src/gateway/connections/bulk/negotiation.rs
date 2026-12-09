//! Admission-bound auxiliary handshake and physical path validation.
use super::super::{Connections, NativeSession};
use super::{
    CONNECT_STAGE_TIMEOUT, HELLO_STAGE_TIMEOUT, PROTOCOL, SecondaryLease, StageError,
    TOTAL_SETUP_CAP,
    monitor::TriggerSignal,
    protocol::{ClientHello, CommitDecision, ServerHello, read_frame, write_frame},
    routes::carrier_converged,
    state::{FailureKind, PhaseGuard},
};
use anyhow::{Context, Result};
use iroh::endpoint::Connection;
use paxri_core::network_log::{EventKind, Level};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, timeout},
};

/// Rotate one interface per attempt; retries cannot repeatedly select an unreachable first NIC.
fn rotate_secondary_interfaces(
    interfaces: &mut [Arc<crate::gateway::egress::PhysicalInterface>],
    attempt_id: u64,
) {
    if !interfaces.is_empty() {
        let start = (attempt_id.wrapping_sub(1) % interfaces.len() as u64) as usize;
        interfaces.rotate_left(start);
    }
}

struct Candidate(Option<Connection>);
impl Drop for Candidate {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            conn.close(0u32.into(), b"unused auxiliary path");
        }
    }
}

impl NativeSession {
    pub(super) async fn prepare_auxiliary(
        &self,
        attempt_id: u64,
        trigger: TriggerSignal,
    ) -> std::result::Result<(), StageError> {
        let Some((_, initial_primary_id)) = self.bulk.selected(&self.conn) else {
            return Err(StageError::new(
                "primary_path",
                FailureKind::TransientTimeout,
                anyhow::anyhow!("primary has no selected path"),
            ));
        };
        let (secondary_lease, prep_failure) = self
            .bulk
            .prepare_secondary_interface(initial_primary_id.local_if(), &self.journal, "initiator")
            .await;

        // Waking another interface can move primary; select candidates using its current path.
        let Some((_, primary_id)) = self.bulk.selected(&self.conn) else {
            return Err(StageError::new(
                "primary_path",
                FailureKind::TransientTimeout,
                anyhow::anyhow!("primary has no selected path"),
            ));
        };
        let mut alt_ifs = self.bulk.secondary_interfaces(primary_id.local_if());
        rotate_secondary_interfaces(&mut alt_ifs, attempt_id);
        let Some(chosen_alt) = alt_ifs.first() else {
            let kind = prep_failure.unwrap_or(FailureKind::NoCandidates);
            return Err(StageError::new(
                "candidates",
                kind,
                anyhow::anyhow!("no eligible secondary physical interface"),
            ));
        };
        let direct_candidates = self.bulk.direct_candidates(&self.conn, chosen_alt).await;

        let _budget = self
            .bulk
            .budget
            .try_acquire()
            .map_err(|e| StageError::new("budget", FailureKind::TransientTimeout, e))?;

        let peer = self.conn.remote_id();
        let conn = timeout(
            CONNECT_STAGE_TIMEOUT,
            self.bulk.endpoint.connect(peer, PROTOCOL),
        )
        .await
        .map_err(|_| {
            StageError::new(
                "connect",
                FailureKind::TransientTimeout,
                anyhow::anyhow!("auxiliary QUIC connect timed out"),
            )
        })?
        .map_err(|e| StageError::new("connect", FailureKind::TransientTimeout, e))?;
        let mut candidate = Candidate(Some(conn.clone()));
        self.bulk
            .isolate_auxiliary_connection(&conn)
            .await
            .map_err(|err| {
                StageError::new("isolate_control", FailureKind::TransientTimeout, err)
            })?;

        let (mut tx, mut rx) = timeout(CONNECT_STAGE_TIMEOUT, conn.open_bi())
            .await
            .map_err(|_| {
                StageError::new(
                    "open_control",
                    FailureKind::TransientTimeout,
                    anyhow::anyhow!("opening auxiliary control stream timed out"),
                )
            })?
            .map_err(|e| StageError::new("open_control", FailureKind::TransientTimeout, e))?;
        let _ = tx.set_priority(super::super::CONTROL_PRIORITY);

        let hello = ClientHello {
            token: self.token,
            local_alt_interfaces: alt_ifs.len().min(u8::MAX as usize) as u8,
        };
        let server_hello: ServerHello = timeout(HELLO_STAGE_TIMEOUT, async {
            write_frame(&mut tx, &hello).await?;
            read_frame(&mut rx).await
        })
        .await
        .map_err(|_| {
            StageError::new(
                "hello",
                FailureKind::TransientTimeout,
                anyhow::anyhow!("auxiliary hello timed out"),
            )
        })?
        .map_err(|e| StageError::new("hello", FailureKind::TransientTimeout, e))?;

        if !server_hello.accepted {
            let reason = server_hello
                .reason
                .unwrap_or_else(|| "peer declined auxiliary path".into());
            let kind = if reason.contains("simultaneous") {
                FailureKind::Preempted
            } else {
                FailureKind::TransientTimeout
            };
            return Err(StageError::new("hello", kind, anyhow::anyhow!(reason)));
        }

        let (addr, aux_identity, carrier) = self
            .negotiate_carrier(
                &conn,
                &mut tx,
                &mut rx,
                &primary_id,
                &alt_ifs,
                &direct_candidates,
                &server_hello,
                prep_failure,
            )
            .await?;

        self.bulk.log_event(
            &self.journal,
            EventKind::Route,
            Level::Info,
            format!(
                "Auxiliary: selected {} candidate {} (local_if={:?}) after {:?} pressure",
                carrier.label(),
                addr,
                aux_identity.local_if(),
                trigger.direction
            ),
        );

        let conn_sel = self.bulk.selected(&conn);
        let primary_sel = self.bulk.selected(&self.conn);
        let still_distinct = conn_sel.as_ref().is_some_and(|(a, _)| a == &addr)
            && primary_sel.as_ref().is_some_and(|(_, p)| {
                !carrier_converged(p, &aux_identity, carrier.bound_local_if())
            });
        if !still_distinct {
            let _ = write_frame(
                &mut tx,
                &CommitDecision::Reject {
                    reason: "paths converged before commit".into(),
                },
            )
            .await;
            return Err(StageError::new(
                "commit",
                FailureKind::PathsConverged,
                anyhow::anyhow!(
                    "paths converged before commit (aux_sel={:?}, expected={addr}, primary_sel={:?}, bound_if={:?})",
                    conn_sel.as_ref().map(|(a, _)| a),
                    primary_sel.as_ref().map(|(_, p)| p),
                    carrier.bound_local_if()
                ),
            ));
        }

        timeout(HELLO_STAGE_TIMEOUT, async {
            write_frame(&mut tx, &CommitDecision::Commit).await?;
            anyhow::ensure!(
                rx.read_u8().await? == 1,
                "peer did not accept auxiliary path"
            );
            Ok::<_, anyhow::Error>(())
        })
        .await
        .map_err(|_| {
            StageError::new(
                "commit",
                FailureKind::TransientTimeout,
                anyhow::anyhow!("auxiliary commit acknowledgement timed out"),
            )
        })?
        .map_err(|e| StageError::new("commit", FailureKind::TransientTimeout, e))?;

        self.install_bulk(
            Some(attempt_id),
            conn,
            addr,
            aux_identity,
            carrier,
            secondary_lease,
            Some((tx, rx)),
        )
        .map_err(|e| StageError::new("install", FailureKind::TransientTimeout, e))?;
        candidate.0.take();
        Ok(())
    }
}

impl Connections {
    pub(in crate::gateway::connections) async fn accept_bulk(
        &self,
        conn: Connection,
    ) -> Result<()> {
        let mut candidate = Candidate(Some(conn.clone()));
        let peer = conn.remote_id();
        let session = self
            .paired_slot(peer)?
            .live()
            .context("missing primary session")?;
        let pool = &session.bulk;
        anyhow::ensure!(
            pool.is_enabled() && self.local_info.borrow().capabilities.bulk_paths,
            "auxiliary paths disabled"
        );
        let _budget = pool.budget.try_acquire()?;
        pool.isolate_auxiliary_connection(&conn).await?;

        let started = Instant::now();
        let (mut tx, mut rx) = timeout(CONNECT_STAGE_TIMEOUT, conn.accept_bi())
            .await
            .context("accepting auxiliary control stream timed out")??;
        let _ = tx.set_priority(super::super::CONTROL_PRIORITY);
        let hello: ClientHello = timeout(HELLO_STAGE_TIMEOUT, read_frame(&mut rx))
            .await
            .context("reading auxiliary hello timed out")??;
        if hello.token != session.token {
            let _ = write_frame(
                &mut tx,
                &ServerHello {
                    accepted: false,
                    reason: Some("auxiliary path is not bound to this admission".into()),
                    responder_alt_interfaces: 0,
                    turn_available: false,
                    relay_urls: Vec::new(),
                },
            )
            .await;
            anyhow::bail!("auxiliary path is not bound to this admission");
        }

        let (attempt_id, handoff_lease) = match pool.begin_inbound(peer, &session.journal) {
            Ok(accepted) => accepted,
            Err(reject) => {
                let _ = write_frame(
                    &mut tx,
                    &ServerHello {
                        accepted: false,
                        reason: Some(reject.message().into()),
                        responder_alt_interfaces: 0,
                        turn_available: false,
                        relay_urls: Vec::new(),
                    },
                )
                .await;
                anyhow::bail!("{}", reject.message());
            }
        };
        let mut guard = PhaseGuard::new(pool.clone(), attempt_id, true);

        let accept = async {
            let (_, initial_primary_id) = pool
                .selected(&session.conn)
                .context("primary has no selected path")?;
            // Prepare responder's secondary physical interface on demand (e.g. Android cellular)
            // only after pairing, token, capability, and race arbitration all succeeded.
            let (prep_lease, _prep_fail) = pool
                .prepare_secondary_interface(
                    initial_primary_id.local_if(),
                    &session.journal,
                    "responder",
                )
                .await;
            #[cfg(target_os = "android")]
            let secondary_lease: SecondaryLease = prep_lease.or_else(|| {
                if pool.multi_routes.interface_count() >= 2 {
                    handoff_lease
                } else {
                    drop(handoff_lease);
                    None
                }
            });
            #[cfg(not(target_os = "android"))]
            let secondary_lease: SecondaryLease = {
                let _ = (prep_lease, handoff_lease);
                ()
            };

            // Interface preparation may have changed the selected primary route.
            let (_, primary_id) = pool
                .selected(&session.conn)
                .context("primary has no selected path")?;
            let mut alt_ifs = pool.secondary_interfaces(primary_id.local_if());
            rotate_secondary_interfaces(&mut alt_ifs, attempt_id);
            let turn_available = pool
                .turn
                .as_ref()
                .is_some_and(|t| t.can_allocate_auxiliary());
            let relay_urls = if pool.aux_relay.is_some() {
                pool.known_relay_urls(alt_ifs.first().map(AsRef::as_ref))
            } else {
                Vec::new()
            };
            write_frame(
                &mut tx,
                &ServerHello {
                    accepted: true,
                    reason: None,
                    responder_alt_interfaces: alt_ifs.len().min(u8::MAX as usize) as u8,
                    turn_available,
                    relay_urls,
                },
            )
            .await?;

            let (addr, aux_identity, carrier) = self
                .accept_carrier(
                    &session,
                    &conn,
                    &mut tx,
                    &mut rx,
                    &alt_ifs,
                    hello.local_alt_interfaces,
                )
                .await?;

            let decision: CommitDecision = timeout(HELLO_STAGE_TIMEOUT, read_frame(&mut rx))
                .await
                .context("waiting for auxiliary commit timed out")??;
            if let CommitDecision::Reject { reason } = decision {
                guard.set_failure(FailureKind::PathsConverged);
                anyhow::bail!("initiator cancelled commit: {reason}");
            }
            anyhow::ensure!(
                pool.selected(&conn).is_some_and(|(a, _)| a == addr)
                    && pool.selected(&session.conn).is_some_and(|(_, p)| {
                        !carrier_converged(&p, &aux_identity, carrier.bound_local_if())
                    }),
                "auxiliary path converged before commit"
            );
            // Finish the handshake before the installed link starts its load reports.
            // Installation is synchronous, so no report can interleave with this acknowledgement.
            tx.write_u8(1).await?;
            session.install_bulk(
                Some(attempt_id),
                conn.clone(),
                addr,
                aux_identity,
                carrier,
                secondary_lease,
                Some((tx, rx)),
            )?;
            guard.disarm();
            Ok::<_, anyhow::Error>(())
        };

        let result = tokio::select! {
            _ = session.conn.closed() => Err(anyhow::anyhow!("primary closed")),
            res = timeout(TOTAL_SETUP_CAP, accept) => match res {
                Ok(inner) => inner,
                Err(_) => Err(anyhow::anyhow!("inbound auxiliary setup timed out")),
            },
        };
        if let Err(err) = &result {
            pool.log_event(
                &session.journal,
                EventKind::Connection,
                Level::Info,
                format!(
                    "Auxiliary inbound ended after {} ms: {err:#}",
                    started.elapsed().as_millis()
                ),
            );
        }
        result?;
        candidate.0.take();
        Ok(())
    }
}
