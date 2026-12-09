//! Sequential selection and validation of direct, TURN, and relay carriers.
use super::super::{Connections, NativeSession};
use super::{
    CARRIER_SETUP_TIMEOUT, CARRIER_VALIDATE_TIMEOUT, DIRECT_PHASE_BUDGET, DIRECT_VALIDATE_TIMEOUT,
    StageError, TOTAL_SETUP_CAP,
    protocol::{PathProposal, PathResponse, ServerHello, read_frame, write_frame},
    routes::{AuxCarrier, PathIdentity, carrier_converged, distinct_paths},
    state::FailureKind,
};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use iroh::{
    TransportAddr,
    endpoint::{Connection, PathId, RecvStream, SendStream},
};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::time::{Instant, timeout};

pub(super) type ChosenCarrier = (TransportAddr, PathIdentity, AuxCarrier);
// Leave time for the peer's bounded allocation or path validation plus a reply.
const CARRIER_REPLY_TIMEOUT: Duration =
    CARRIER_SETUP_TIMEOUT.saturating_add(CARRIER_VALIDATE_TIMEOUT);

fn carrier_failure(session: &NativeSession, message: String) {
    session.bulk.log_event(
        &session.journal,
        paxri_core::network_log::EventKind::Route,
        paxri_core::network_log::Level::Debug,
        format!("Auxiliary candidate: {message}"),
    );
}

/// Only local work done before sending an offer is safe to abandon and retry here.
async fn prepare_local_carrier<T>(
    session: &NativeSession,
    stage: &str,
    work: impl Future<Output = Result<T>>,
) -> Option<T> {
    match timeout(CARRIER_SETUP_TIMEOUT, work).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(err)) => {
            carrier_failure(session, format!("{stage}: {err:#}"));
            None
        }
        Err(_) => {
            carrier_failure(session, format!("{stage} timed out"));
            None
        }
    }
}

/// An incomplete or late reply ends this handshake. Never reuse a partially read frame.
async fn exchange_path(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    proposal: &PathProposal,
) -> Result<PathResponse> {
    timeout(CARRIER_REPLY_TIMEOUT, async {
        write_frame(tx, proposal).await?;
        read_frame(rx).await
    })
    .await
    .context("auxiliary candidate reply timed out")?
}

async fn read_proposal(rx: &mut RecvStream, budget: Duration) -> Result<PathProposal> {
    timeout(budget, read_frame(rx))
        .await
        .context("waiting for auxiliary path proposal timed out")?
}

impl NativeSession {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn negotiate_carrier(
        &self,
        conn: &Connection,
        tx: &mut SendStream,
        rx: &mut RecvStream,
        primary_id: &PathIdentity,
        alt_ifs: &[Arc<crate::gateway::egress::PhysicalInterface>],
        direct_candidates: &[TransportAddr],
        server_hello: &ServerHello,
        prep_failure: Option<FailureKind>,
    ) -> std::result::Result<ChosenCarrier, StageError> {
        let mut attempted = false;
        let choice = self
            .select_carrier(
                conn,
                tx,
                rx,
                primary_id,
                alt_ifs,
                direct_candidates,
                server_hello,
                &mut attempted,
            )
            .await
            .map_err(|err| StageError::new("select_carrier", FailureKind::TransientTimeout, err))?;
        choice.ok_or_else(|| {
            let kind = if attempted {
                FailureKind::TransientTimeout
            } else {
                prep_failure.unwrap_or(FailureKind::NoCandidates)
            };
            StageError::new(
                "select_carrier",
                kind,
                anyhow::anyhow!("no validated alternate path"),
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn select_carrier(
        &self,
        conn: &Connection,
        tx: &mut SendStream,
        rx: &mut RecvStream,
        primary_id: &PathIdentity,
        alt_ifs: &[Arc<crate::gateway::egress::PhysicalInterface>],
        direct_candidates: &[TransportAddr],
        server_hello: &ServerHello,
        attempted: &mut bool,
    ) -> Result<Option<ChosenCarrier>> {
        let (control_path, _) = self
            .bulk
            .selected(conn)
            .context("missing auxiliary control path")?;

        // Direct validation has not sent a proposal yet. A failed candidate or a complete
        // rejection can fall back once the control connection is pinned to its initial path.
        if !direct_candidates.is_empty() {
            *attempted = true;
            let start = self.bulk.next_cursor(direct_candidates.len());
            let deadline = Instant::now() + DIRECT_PHASE_BUDGET;
            for addr in direct_candidates
                .iter()
                .cycle()
                .skip(start)
                .take(direct_candidates.len().min(3))
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining < Duration::from_millis(200) {
                    break;
                }
                let valid = self
                    .validate_client_path(conn, addr, remaining.min(DIRECT_VALIDATE_TIMEOUT))
                    .await;
                match valid {
                    Ok((id, identity)) if distinct_paths(primary_id, &identity) => {
                        match exchange_path(tx, rx, &PathProposal::Direct { path_id: id }).await? {
                            PathResponse::Ready => {
                                return Ok(Some((addr.clone(), identity, AuxCarrier::None)));
                            }
                            PathResponse::Rejected { reason } => {
                                carrier_failure(self, format!("direct {addr} rejected: {reason}"));
                            }
                            _ => anyhow::bail!("unexpected direct candidate reply"),
                        }
                    }
                    Ok(_) => carrier_failure(self, format!("direct {addr} matches primary")),
                    Err(err) => carrier_failure(self, format!("direct {addr}: {err:#}")),
                }
                self.restore_control_path(conn, &control_path).await?;
            }
        }

        let any_cross_nic = !alt_ifs.is_empty() || server_hello.responder_alt_interfaces > 0;
        let chosen_alt = alt_ifs.first();
        let alt_if_id = chosen_alt.map(|i| i.network.id);
        let alt_watch =
            chosen_alt.and_then(|i| self.bulk.multi_routes.watch_interface(i.network.id));
        anyhow::ensure!(
            chosen_alt.is_none() || alt_watch.is_some(),
            "secondary interface disappeared before carrier setup"
        );

        // Local allocation failures and explicit offer rejections can try the next carrier.
        // Once activated, a carrier owns this connection: a later failure ends the attempt.
        if any_cross_nic
            && server_hello.turn_available
            && let Some(turn_net) = &self.bulk.turn
            && turn_net.can_allocate_auxiliary()
        {
            *attempted = true;
            if let Some(pending) = prepare_local_carrier(
                self,
                &format!("TURN allocation (if={alt_if_id:?})"),
                turn_net.allocate_auxiliary(|_| None, alt_watch.clone(), alt_if_id),
            )
            .await
            {
                let offer = PathProposal::AuxTurnOffer {
                    candidate: pending.candidate(),
                };
                match exchange_path(tx, rx, &offer).await? {
                    PathResponse::AuxTurnAnswer {
                        candidate: peer_cand,
                    } => {
                        let carrier = timeout(
                            CARRIER_SETUP_TIMEOUT,
                            turn_net.activate_auxiliary(
                                pending,
                                peer_cand,
                                self.bulk.endpoint.clone(),
                                conn.clone(),
                            ),
                        )
                        .await
                        .context("auxiliary TURN activation timed out")??;
                        let target = TransportAddr::Custom(carrier.addr.clone());
                        let (id, identity) = self
                            .validate_client_path(conn, &target, CARRIER_VALIDATE_TIMEOUT)
                            .await?;
                        anyhow::ensure!(
                            !carrier_converged(primary_id, &identity, carrier.bound_local_if),
                            "auxiliary TURN converged onto primary"
                        );
                        match exchange_path(tx, rx, &PathProposal::AuxTurnSelect { path_id: id })
                            .await?
                        {
                            PathResponse::Ready => {
                                return Ok(Some((target, identity, AuxCarrier::Turn(carrier))));
                            }
                            PathResponse::Rejected { reason } => {
                                anyhow::bail!("TURN path rejected: {reason}")
                            }
                            _ => anyhow::bail!("unexpected auxiliary TURN selection reply"),
                        }
                    }
                    PathResponse::Rejected { reason } => {
                        carrier_failure(self, format!("TURN offer rejected: {reason}"));
                    }
                    _ => anyhow::bail!("unexpected auxiliary TURN offer reply"),
                }
            }
        }

        if any_cross_nic && let Some(aux_relay) = &self.bulk.aux_relay {
            let shared_relays = self.bulk.shared_relay_urls(&server_hello.relay_urls);
            let local_relays = self.bulk.relay_status.borrow().clone();
            let mut relay_attempts = 0;
            for url in shared_relays {
                if relay_attempts == 2 {
                    break;
                }
                if !crate::gateway::aux_relay::allowed_url(
                    &self.bulk.endpoint,
                    conn.remote_id(),
                    &local_relays,
                    &url,
                )
                .await
                {
                    continue;
                }
                relay_attempts += 1;
                *attempted = true;
                let iface = alt_watch.clone().unwrap_or_else(|| {
                    if self.bulk.allow_primary_bypass {
                        self.bulk.multi_routes.selected(&url)
                    } else {
                        iroh_relay::client::InterfaceWatch::default().with_system_proxy()
                    }
                });
                let Some(pending) = prepare_local_carrier(
                    self,
                    &format!("relay {url} connection (if={alt_if_id:?})"),
                    aux_relay.connect(url.clone(), iface, alt_if_id),
                )
                .await
                else {
                    continue;
                };
                let offer = PathProposal::AuxRelayOffer {
                    candidate: pending.candidate(),
                };
                match exchange_path(tx, rx, &offer).await? {
                    PathResponse::AuxRelayAnswer {
                        candidate: peer_cand,
                    } => {
                        let carrier = timeout(
                            CARRIER_SETUP_TIMEOUT,
                            aux_relay.activate(
                                pending,
                                peer_cand,
                                self.bulk.endpoint.clone(),
                                conn.clone(),
                            ),
                        )
                        .await
                        .context("auxiliary relay activation timed out")??;
                        let target = TransportAddr::Custom(carrier.addr.clone());
                        let (id, identity) = self
                            .validate_client_path(conn, &target, CARRIER_VALIDATE_TIMEOUT)
                            .await?;
                        anyhow::ensure!(
                            !carrier_converged(primary_id, &identity, carrier.local_if),
                            "auxiliary relay converged onto primary"
                        );
                        match exchange_path(tx, rx, &PathProposal::AuxRelaySelect { path_id: id })
                            .await?
                        {
                            PathResponse::Ready => {
                                return Ok(Some((target, identity, AuxCarrier::Relay(carrier))));
                            }
                            PathResponse::Rejected { reason } => {
                                anyhow::bail!("relay path rejected: {reason}")
                            }
                            _ => anyhow::bail!("unexpected auxiliary relay selection reply"),
                        }
                    }
                    PathResponse::Rejected { reason } => {
                        carrier_failure(self, format!("relay {url} offer rejected: {reason}"));
                    }
                    _ => anyhow::bail!("unexpected auxiliary relay offer reply"),
                }
            }
        }

        write_frame(
            tx,
            &PathProposal::Abort {
                reason: "no validated alternate carrier".into(),
            },
        )
        .await?;
        Ok(None)
    }

    pub(super) async fn restore_control_path(
        &self,
        conn: &Connection,
        address: &TransportAddr,
    ) -> Result<()> {
        self.validate_client_path(conn, address, CARRIER_VALIDATE_TIMEOUT)
            .await
            .context("restoring auxiliary control path")?;
        Ok(())
    }

    pub(super) async fn validate_client_path(
        &self,
        conn: &Connection,
        addr: &TransportAddr,
        budget: Duration,
    ) -> Result<(u32, PathIdentity)> {
        let valid = async {
            if let TransportAddr::Relay(url) = addr {
                self.bulk.endpoint.connect_path_relay(url.clone()).await;
            }
            anyhow::ensure!(
                self.bulk
                    .endpoint
                    .prefer_connection_path(conn, addr.clone())
                    .await,
                "endpoint rejected path preference"
            );
            let peer = conn.remote_id();
            let mut updates = std::pin::pin!(conn.paths_stream());
            while let Some(paths) = updates.next().await {
                if let Some(path) = paths
                    .iter()
                    .find(|p| p.is_selected() && p.remote_addr() == addr)
                {
                    let identity = self.bulk.path_identity(peer, addr, Some(path.local_addr()));
                    return Ok((path.id().to_string().parse::<u32>()?, identity));
                }
            }
            anyhow::bail!("auxiliary path closed");
        };
        timeout(budget, valid)
            .await
            .context("path validation timed out")?
    }
}

impl Connections {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn accept_carrier(
        &self,
        session: &NativeSession,
        conn: &Connection,
        tx: &mut SendStream,
        rx: &mut RecvStream,
        alt_ifs: &[Arc<crate::gateway::egress::PhysicalInterface>],
        peer_alt_interfaces: u8,
    ) -> Result<ChosenCarrier> {
        let pool = &session.bulk;
        let (control_path, _) = pool
            .selected(conn)
            .context("missing auxiliary control path")?;
        let chosen_alt = alt_ifs.first();
        let alt_if_id = chosen_alt.map(|i| i.network.id);
        let alt_watch = chosen_alt.and_then(|i| pool.multi_routes.watch_interface(i.network.id));
        anyhow::ensure!(
            chosen_alt.is_none() || alt_watch.is_some(),
            "secondary interface disappeared before accepting carrier"
        );
        let any_cross_nic = !alt_ifs.is_empty() || peer_alt_interfaces > 0;

        loop {
            // Local preparation may fail before the peer sends any offer and advance to the
            // next carrier. Allow those sequential attempts within the overall setup cap.
            let proposal = read_proposal(rx, TOTAL_SETUP_CAP).await?;
            match proposal {
                PathProposal::Direct { path_id } => {
                    match self
                        .pin_inbound_path(session, conn, PathId::from(path_id))
                        .await
                    {
                        Ok((addr, identity)) if identity.is_direct() => {
                            write_frame(tx, &PathResponse::Ready).await?;
                            return Ok((addr, identity, AuxCarrier::None));
                        }
                        result => {
                            session.restore_control_path(conn, &control_path).await?;
                            let reason = match result {
                                Err(err) => format!("{err:#}"),
                                Ok(_) => "requested direct path is not direct".into(),
                            };
                            write_frame(tx, &PathResponse::Rejected { reason }).await?;
                        }
                    }
                }
                PathProposal::AuxTurnOffer {
                    candidate: peer_cand,
                } => {
                    if !any_cross_nic || pool.turn.is_none() {
                        write_frame(
                            tx,
                            &PathResponse::Rejected {
                                reason: "cross-interface TURN unavailable".into(),
                            },
                        )
                        .await?;
                        continue;
                    }
                    let turn_net = pool.turn.as_ref().expect("checked TURN availability");
                    let Some(pending) = prepare_local_carrier(
                        session,
                        &format!("inbound TURN allocation (if={alt_if_id:?})"),
                        turn_net.allocate_auxiliary(|_| None, alt_watch.clone(), alt_if_id),
                    )
                    .await
                    else {
                        write_frame(
                            tx,
                            &PathResponse::Rejected {
                                reason: "TURN allocation failed".into(),
                            },
                        )
                        .await?;
                        continue;
                    };
                    write_frame(
                        tx,
                        &PathResponse::AuxTurnAnswer {
                            candidate: pending.candidate(),
                        },
                    )
                    .await?;
                    let carrier = timeout(
                        CARRIER_SETUP_TIMEOUT,
                        turn_net.activate_auxiliary(
                            pending,
                            peer_cand,
                            pool.endpoint.clone(),
                            conn.clone(),
                        ),
                    )
                    .await
                    .context("inbound auxiliary TURN activation timed out")??;
                    let PathProposal::AuxTurnSelect { path_id } =
                        read_proposal(rx, CARRIER_REPLY_TIMEOUT).await?
                    else {
                        anyhow::bail!("expected auxiliary TURN selection");
                    };
                    let (addr, identity) = self
                        .pin_inbound_path(session, conn, PathId::from(path_id))
                        .await?;
                    anyhow::ensure!(
                        addr == TransportAddr::Custom(carrier.addr.clone()),
                        "selected path does not match offered TURN carrier"
                    );
                    write_frame(tx, &PathResponse::Ready).await?;
                    return Ok((addr, identity, AuxCarrier::Turn(carrier)));
                }
                PathProposal::AuxRelayOffer {
                    candidate: peer_cand,
                } => {
                    let local_relays = pool.relay_status.borrow().clone();
                    if !any_cross_nic
                        || pool.aux_relay.is_none()
                        || !peer_cand.valid()
                        || !crate::gateway::aux_relay::allowed_url(
                            &pool.endpoint,
                            conn.remote_id(),
                            &local_relays,
                            &peer_cand.url,
                        )
                        .await
                    {
                        write_frame(
                            tx,
                            &PathResponse::Rejected {
                                reason: "auxiliary relay is unavailable or not allowed".into(),
                            },
                        )
                        .await?;
                        continue;
                    }
                    let aux_relay = pool.aux_relay.as_ref().expect("checked relay availability");
                    let iface = alt_watch.clone().unwrap_or_else(|| {
                        if pool.allow_primary_bypass {
                            pool.multi_routes.selected(&peer_cand.url)
                        } else {
                            iroh_relay::client::InterfaceWatch::default().with_system_proxy()
                        }
                    });
                    let Some(pending) = prepare_local_carrier(
                        session,
                        &format!("inbound relay {} (if={alt_if_id:?})", peer_cand.url),
                        aux_relay.connect(peer_cand.url.clone(), iface, alt_if_id),
                    )
                    .await
                    else {
                        write_frame(
                            tx,
                            &PathResponse::Rejected {
                                reason: "auxiliary relay connection failed".into(),
                            },
                        )
                        .await?;
                        continue;
                    };
                    write_frame(
                        tx,
                        &PathResponse::AuxRelayAnswer {
                            candidate: pending.candidate(),
                        },
                    )
                    .await?;
                    let carrier = timeout(
                        CARRIER_SETUP_TIMEOUT,
                        aux_relay.activate(pending, peer_cand, pool.endpoint.clone(), conn.clone()),
                    )
                    .await
                    .context("inbound auxiliary relay activation timed out")??;
                    let PathProposal::AuxRelaySelect { path_id } =
                        read_proposal(rx, CARRIER_REPLY_TIMEOUT).await?
                    else {
                        anyhow::bail!("expected auxiliary relay selection");
                    };
                    let (addr, identity) = self
                        .pin_inbound_path(session, conn, PathId::from(path_id))
                        .await?;
                    anyhow::ensure!(
                        addr == TransportAddr::Custom(carrier.addr.clone()),
                        "selected path does not match offered relay carrier"
                    );
                    write_frame(tx, &PathResponse::Ready).await?;
                    return Ok((addr, identity, AuxCarrier::Relay(carrier)));
                }
                PathProposal::Abort { reason } => {
                    anyhow::bail!("peer aborted auxiliary setup: {reason}");
                }
                PathProposal::AuxTurnSelect { .. } | PathProposal::AuxRelaySelect { .. } => {
                    anyhow::bail!("received auxiliary path selection without an offer");
                }
            }
        }
    }

    pub(super) async fn pin_inbound_path(
        &self,
        session: &NativeSession,
        conn: &Connection,
        id: PathId,
    ) -> Result<(TransportAddr, PathIdentity)> {
        let pool = &session.bulk;
        let addr = timeout(CARRIER_VALIDATE_TIMEOUT, async {
            let mut updates = std::pin::pin!(conn.paths_stream());
            while let Some(paths) = updates.next().await {
                if let Some(path) = paths.iter().find(|p| p.id() == id) {
                    return Ok::<_, anyhow::Error>(path.remote_addr().clone());
                }
            }
            anyhow::bail!("auxiliary path closed");
        })
        .await
        .context("timed out waiting for inbound path")??;

        let (_, identity) = session
            .validate_client_path(conn, &addr, CARRIER_VALIDATE_TIMEOUT)
            .await
            .context("pinning inbound auxiliary path")?;
        anyhow::ensure!(
            pool.selected(&session.conn)
                .is_some_and(|(_, p)| distinct_paths(&p, &identity)),
            "auxiliary path matches primary"
        );
        Ok((addr, identity))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::connections::bulk::Bulk;
    use crate::journal::ConnectionLog;
    use iroh::{Endpoint, RelayMode, endpoint::presets};
    use std::net::Ipv4Addr;
    use tokio::{
        io::AsyncWriteExt,
        sync::{Semaphore, mpsc, watch},
    };

    async fn session_pair() -> Result<(Endpoint, Endpoint, NativeSession, Connection)> {
        let bind = || {
            Endpoint::builder(presets::Minimal)
                .clear_ip_transports()
                .bind_addr((Ipv4Addr::LOCALHOST, 0))
                .map(|builder| builder.relay_mode(RelayMode::Disabled))
        };
        let a = bind()?.bind().await?;
        let b = bind()?
            .alpns(vec![super::super::PROTOCOL.to_vec()])
            .bind()
            .await?;
        let (conn, peer_conn) = tokio::try_join!(
            async { Ok::<_, anyhow::Error>(a.connect(b.addr(), super::super::PROTOCOL).await?) },
            async { Ok::<_, anyhow::Error>(b.accept().await.context("endpoint closed")?.await?) },
        )?;
        let (incoming, _rx) = mpsc::channel(4);
        let (_relay_tx, relay_rx) = watch::channel(Vec::new());
        let bulk = Arc::new(Bulk::new(
            true,
            a.clone(),
            incoming,
            Arc::new(Semaphore::new(4)),
            Arc::new(Semaphore::new(2)),
            None,
            None,
            None,
            Default::default(),
            false,
            relay_rx,
        ));
        let session = NativeSession {
            journal: ConnectionLog::detached(),
            conn,
            token: [0; 16],
            bulk,
            turn: None,
            direct: None,
            aux_relay: None,
            connected_at_ms: 0,
            activity: Default::default(),
            probe: Default::default(),
        };
        Ok((a, b, session, peer_conn))
    }

    async fn negotiate_test_direct(
        session: &NativeSession,
        tx: &mut SendStream,
        rx: &mut RecvStream,
    ) -> std::result::Result<ChosenCarrier, StageError> {
        let (path, _) = session.bulk.selected(&session.conn).unwrap();
        // Two candidate slots use a validated loopback path so only the wire exchange
        // determines whether another proposal is sent.
        let candidates = [path.clone(), path];
        let primary = PathIdentity::Direct {
            local_if: None,
            local_ip: None,
            remote: "203.0.113.1".parse().unwrap(),
        };
        let hello = ServerHello {
            accepted: true,
            reason: None,
            responder_alt_interfaces: 0,
            turn_available: false,
            relay_urls: Vec::new(),
        };
        session
            .negotiate_carrier(
                &session.conn,
                tx,
                rx,
                &primary,
                &[],
                &candidates,
                &hello,
                None,
            )
            .await
    }

    #[tokio::test]
    async fn partial_reply_ends_attempt_without_sending_another_candidate() -> Result<()> {
        let (a, b, session, peer) = session_pair().await?;
        let (mut tx, mut rx) = session.conn.open_bi().await?;
        let responder = tokio::spawn(async move {
            let (mut tx, mut rx) = peer.accept_bi().await?;
            assert!(matches!(
                read_frame::<PathProposal>(&mut rx).await?,
                PathProposal::Direct { .. }
            ));
            // Timeout after consuming half the length prefix. Reusing this stream would
            // lose framing and, in the old loop, send the next candidate anyway.
            tx.write_u8(0).await?;
            Ok::<_, anyhow::Error>(read_frame::<PathProposal>(&mut rx).await.is_ok())
        });
        let error = timeout(
            CARRIER_REPLY_TIMEOUT + Duration::from_secs(2),
            negotiate_test_direct(&session, &mut tx, &mut rx),
        )
        .await?
        .expect_err("a partial reply cannot qualify a path");
        assert!(
            error.to_string().contains("candidate reply timed out"),
            "{error}"
        );
        tx.finish()?;
        drop(rx);
        assert!(
            !timeout(Duration::from_secs(1), responder).await???,
            "the failed exchange must not dispatch a second candidate"
        );
        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn complete_rejection_can_try_the_next_candidate() -> Result<()> {
        let (a, b, session, peer) = session_pair().await?;
        let (mut tx, mut rx) = session.conn.open_bi().await?;
        let responder = tokio::spawn(async move {
            let (mut tx, mut rx) = peer.accept_bi().await?;
            assert!(matches!(
                read_frame::<PathProposal>(&mut rx).await?,
                PathProposal::Direct { .. }
            ));
            write_frame(
                &mut tx,
                &PathResponse::Rejected {
                    reason: "try next path".into(),
                },
            )
            .await?;
            assert!(matches!(
                read_frame::<PathProposal>(&mut rx).await?,
                PathProposal::Direct { .. }
            ));
            write_frame(&mut tx, &PathResponse::Ready).await?;
            tx.finish()?;
            let _ = tx.stopped().await;
            Ok::<_, anyhow::Error>(())
        });
        timeout(
            Duration::from_secs(5),
            negotiate_test_direct(&session, &mut tx, &mut rx),
        )
        .await??;
        responder.await??;
        a.close().await;
        b.close().await;
        Ok(())
    }
}
