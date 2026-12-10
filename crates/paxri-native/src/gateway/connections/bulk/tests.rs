use super::super::NativeSession;
use super::link::{Link, Usage};
use super::monitor::{TriggerDirection, TriggerSignal};
use super::protocol::{DelegateReject, DelegateReply, DelegateRequest, read_frame, write_frame};
use super::routes::{
    AuxCarrier, PathIdentity, carrier_converged, distinct_paths, order_direct_candidates,
    permits_secondary_prepare,
};
use super::state::{FailureKind, InboundReject, Phase, PhaseGuard};
use super::{Bulk, DELEGATE, DIRECT_CANDIDATE_LIMIT, IDLE, PROTOCOL, RETIRE_COOLDOWN};
use crate::journal::ConnectionLog;
use anyhow::{Context, Result};
use iroh::{Endpoint, TransportAddr, endpoint::Connection};
use paxri_core::{StreamKind, session::FileDirection};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Semaphore, mpsc, watch},
    time::{Instant, timeout},
};

impl NativeSession {
    pub(in crate::gateway::connections) fn install_test_auxiliary(
        &self,
        conn: Connection,
        address: TransportAddr,
        control: (iroh::endpoint::SendStream, iroh::endpoint::RecvStream),
    ) -> Result<()> {
        let identity = self.bulk.path_identity(conn.remote_id(), &address, None);
        let (attempt_id, lease) = self.bulk.begin_inbound(conn.remote_id(), &self.journal)
            .map_err(|err| anyhow::anyhow!("test auxiliary admission: {}", err.message()))?;
        self.install_bulk(
            attempt_id,
            conn,
            address,
            identity,
            AuxCarrier::Direct { secondary_if: None },
            lease,
            control,
        )
    }

    pub(in crate::gateway::connections) async fn wait_for_test_peer_report(&self) -> Result<()> {
        let link = self.bulk.live().context("test auxiliary is active")?;
        timeout(Duration::from_secs(3), async {
            while !link.usage.lock().unwrap().peer.admits(Instant::now(), None, 1) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.context("waiting for the peer's first unpressured auxiliary report")
    }

    pub(in crate::gateway::connections) fn test_peer_primary_pressure(&self) -> (bool, bool) {
        self.bulk
            .live()
            .map(|link| {
                link.usage
                    .lock()
                    .expect("bulk stream count")
                    .peer
                    .primary_pressure(Instant::now(), false, false)
            })
            .unwrap_or_default()
    }

    pub(in crate::gateway::connections) fn set_test_primary_pressure(&self, tx: bool, rx: bool) {
        self.bulk.set_pressure(tx, rx);
    }

    pub(in crate::gateway::connections) fn set_test_auxiliary_pressure(&self, tx: bool, rx: bool) {
        let link = self.bulk.live().expect("test auxiliary is active");
        link.usage
            .lock()
            .expect("bulk stream count")
            .load
            .observe(Instant::now(), tx, rx);
    }

    pub(in crate::gateway::connections) async fn send_test_delegate(
        &self,
        peer_direction: TriggerDirection,
        observed_bps: u64,
    ) -> Result<DelegateReply> {
        let (mut tx, mut rx) = self.conn.open_bi().await?;
        let _ = tx.set_priority(paxri_core::session::priority::CONTROL);
        tx.write_u8(DELEGATE).await?;
        write_frame(
            &mut tx,
            &DelegateRequest {
                peer_direction,
                observed_bps,
            },
        )
        .await?;
        tx.finish()?;
        read_frame::<DelegateReply>(&mut rx).await
    }

    pub(in crate::gateway::connections) async fn trigger_test_bulk_prepare(
        &self,
        direction: TriggerDirection,
        tx_goodput_bps: Option<u64>,
        rx_goodput_bps: Option<u64>,
    ) -> Result<()> {
        let mut watch = self.bulk.telemetry.peer_topology.subscribe();
        timeout(Duration::from_secs(5), watch.wait_for(Option::is_some))
            .await
            .context("timed out waiting for bulk capability exchange")??;
        let (attempt_id, cancel_rx) = self
            .bulk
            .begin_outgoing()
            .map_err(|r| anyhow::anyhow!("begin_outgoing rejected: {r:?}"))?;
        let trigger = TriggerSignal {
            direction,
            tx_goodput_bps,
            rx_goodput_bps,
        };
        self.run_outgoing_attempt(attempt_id, cancel_rx, trigger)
            .await;
        anyhow::ensure!(
            self.bulk.has_live_link.load(Ordering::Acquire),
            "auxiliary link was not installed; journal={:?}",
            self.journal.messages()
        );
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn direct_candidate_retries_explore_after_failure_expiry() {
    use crate::gateway::egress::{Network, NetworkTransport, Reachability, Routes};
    let routes = Routes::with_networks(vec![Network {
        id: 2,
        addresses: vec!["192.0.2.2".parse().unwrap()],
        dns: vec![],
        transport: NetworkTransport::Ethernet,
        default: false,
    }]);
    let interface = routes.candidates()[0].clone();
    let peer = iroh::SecretKey::generate().public();
    let candidates: Vec<_> = (1..=10)
        .map(|port| TransportAddr::Ip((Ipv4Addr::new(198, 51, 100, 1), port).into()))
        .collect();
    let mut attempted = std::collections::BTreeSet::new();
    // A long retry backoff (or intermittent traffic) expires every negative
    // observation. Rebuilding the list must still explore beyond the first three.
    for cursor in 0..candidates.len() {
        let mut ordered = candidates.clone();
        order_direct_candidates(&mut ordered, &interface, peer, cursor);
        for addr in ordered.iter().take(DIRECT_CANDIDATE_LIMIT) {
            attempted.insert(addr.clone());
            interface.record_direct(peer, addr.clone(), Reachability::Failed);
        }
        tokio::time::advance(Duration::from_secs(61)).await;
    }
    assert_eq!(attempted.len(), candidates.len());

    // Proven paths lead alternating retries; known failures always remain last.
    let reachable = candidates[8].clone();
    let failed = candidates[9].clone();
    interface.record_direct(peer, reachable.clone(), Reachability::Reachable(None));
    interface.record_direct(peer, failed.clone(), Reachability::Failed);
    for cursor in 0..candidates.len() {
        let mut ordered = candidates.clone();
        order_direct_candidates(&mut ordered, &interface, peer, cursor);
        let reachable_slot = cursor % 2;
        assert_eq!(ordered.get(reachable_slot), Some(&reachable));
        if reachable_slot == 1 {
            assert_eq!(interface.direct_reachability(peer, &ordered[0]), Reachability::Unknown);
        }
        assert_eq!(ordered.last(), Some(&failed));
    }
}

#[tokio::test(start_paused = true)]
async fn direct_candidate_rejections_still_allow_unknown_exploration() {
    use crate::gateway::egress::{Network, NetworkTransport, Reachability, Routes};
    let routes = Routes::with_networks(vec![Network {
        id: 2,
        addresses: vec!["192.0.2.2".parse().unwrap()],
        dns: vec![],
        transport: NetworkTransport::Ethernet,
        default: false,
    }]);
    let interface = routes.candidates()[0].clone();
    let peer = iroh::SecretKey::generate().public();
    let candidates: Vec<_> = (1..=8)
        .map(|port| TransportAddr::Ip((Ipv4Addr::new(198, 51, 100, 1), port).into()))
        .collect();
    for addr in candidates.iter().take(DIRECT_CANDIDATE_LIMIT) {
        interface.record_direct(peer, addr.clone(), Reachability::Reachable(None));
    }
    let failed = candidates.last().unwrap();
    interface.record_direct(peer, failed.clone(), Reachability::Failed);
    let unknowns: std::collections::BTreeSet<_> = candidates[DIRECT_CANDIDATE_LIMIT..candidates.len() - 1]
        .iter().cloned().collect();
    let mut explored = std::collections::BTreeSet::new();
    for cursor in 0..unknowns.len() {
        let mut ordered = candidates.clone();
        order_direct_candidates(&mut ordered, &interface, peer, cursor);
        let attempts = &ordered[..DIRECT_CANDIDATE_LIMIT];
        let explore_slot = if cursor % 2 == 0 { DIRECT_CANDIDATE_LIMIT - 1 } else { 0 };
        assert!(attempts.iter().enumerate().all(|(slot, addr)| {
            slot == explore_slot
                || matches!(interface.direct_reachability(peer, addr), Reachability::Reachable(_))
        }));
        let alternative = &attempts[explore_slot];
        assert_eq!(interface.direct_reachability(peer, alternative), Reachability::Unknown);
        assert!(explored.insert(alternative.clone()));
        assert_eq!(ordered.last(), Some(failed));

        // Validation succeeds, but the peer rejects the path as redundant.
        // Refreshing that valid network fact must not suppress other alternatives.
        for addr in attempts {
            interface.record_direct(peer, addr.clone(), Reachability::Reachable(None));
        }
    }
    assert_eq!(explored, unknowns);
    let mut ordered = candidates.clone();
    order_direct_candidates(&mut ordered, &interface, peer, unknowns.len());
    assert!(ordered[..DIRECT_CANDIDATE_LIMIT].iter().all(|addr| {
        matches!(interface.direct_reachability(peer, addr), Reachability::Reachable(_))
    }));
    assert_eq!(ordered.last(), Some(failed), "failed paths never receive the exploration slot");

    // A rejection plus path restoration can leave time for only the first slot.
    // Expired negative observations keep both groups stable; odd and even group
    // sizes must each be fully explored on their alternating retries.
    for reachable_count in 1..=4 {
        for unknown_count in [3, 4] {
            let peer = iroh::SecretKey::generate().public();
            let candidates: Vec<_> = (0..reachable_count + unknown_count)
                .map(|i| TransportAddr::Ip((Ipv4Addr::new(198, 51, 100, 1), i as u16 + 1).into()))
                .collect();
            let reachable: std::collections::BTreeSet<_> = candidates[..reachable_count]
                .iter().cloned().collect();
            for addr in &reachable {
                interface.record_direct(peer, addr.clone(), Reachability::Reachable(None));
            }
            let unknowns: std::collections::BTreeSet<_> = candidates[reachable_count..]
                .iter().cloned().collect();
            let mut retried = std::collections::BTreeSet::new();
            let mut explored = std::collections::BTreeSet::new();
            for cursor in 0..reachable_count.max(unknown_count) * 2 {
                let mut ordered = candidates.clone();
                order_direct_candidates(&mut ordered, &interface, peer, cursor);
                let first = &ordered[0];
                if cursor % 2 == 0 {
                    assert!(matches!(
                        interface.direct_reachability(peer, first),
                        Reachability::Reachable(_),
                    ));
                    retried.insert(first.clone());
                    interface.record_direct(peer, first.clone(), Reachability::Reachable(None));
                } else {
                    assert_eq!(interface.direct_reachability(peer, first), Reachability::Unknown);
                    explored.insert(first.clone());
                    interface.record_direct(peer, first.clone(), Reachability::Failed);
                }
                tokio::time::advance(Duration::from_secs(61)).await;
            }
            assert_eq!(
                retried, reachable,
                "first-slot retries must cover all {reachable_count} reachable paths",
            );
            assert_eq!(
                explored, unknowns,
                "first-slot exploration must cover {unknown_count} unknowns alongside {reachable_count} reachable paths",
            );
        }
    }
}

#[tokio::test]
async fn direct_candidate_cursors_progress_independently_and_drop_removed_interfaces() -> Result<()> {
    use crate::gateway::egress::{Network, NetworkTransport, Routes};
    let network = |id| Network {
        id,
        addresses: vec!["192.0.2.2".parse().unwrap()],
        dns: vec![],
        transport: NetworkTransport::Ethernet,
        default: false,
    };
    let routes = Routes::with_networks(vec![network(2), network(3)]);
    let ep = state_test_endpoint().await?;
    let mut bulk = test_bulk(ep.clone()).await;
    Arc::get_mut(&mut bulk).unwrap().multi_routes = routes.clone();
    for expected in 0..4 {
        assert_eq!(bulk.next_direct_cursor(2), expected);
        assert_eq!(bulk.next_direct_cursor(3), expected);
    }
    routes.replace(vec![network(3)]);
    assert_eq!(bulk.next_direct_cursor(3), 4);
    assert_eq!(bulk.next_direct_cursor(2), 0);
    assert_eq!(bulk.state.lock().unwrap().direct_cursors.len(), 1);
    routes.replace(vec![network(2), network(3)]);
    assert_eq!(bulk.next_direct_cursor(2), 0);
    assert_eq!(bulk.next_direct_cursor(3), 5);
    ep.close().await;
    Ok(())
}

#[tokio::test]
async fn relay_shortlist_keeps_peer_fallbacks_without_bypassing_dial_authorization() -> Result<()> {
    use crate::gateway::egress::{Network, NetworkTransport, Reachability, Routes};
    use paxri_core::connection::RelayNodeStatus;
    let urls: Vec<paxri_config::Url> = (0..9)
        .map(|i| format!("https://relay-{i}.example/").parse().unwrap())
        .collect();
    let rows: Vec<_> = urls.iter().cloned().map(|url| RelayNodeStatus {
        url,
        connected: false,
        checked_at_ms: None,
        rtt_ms: None,
        routes: None,
    }).collect();
    let ep = state_test_endpoint().await?;
    let peer = iroh::SecretKey::generate().public();
    let mut bulk = test_bulk(ep.clone()).await;
    Arc::get_mut(&mut bulk).unwrap().relay_status = watch::channel(rows.clone()).1;
    let first = urls[0].clone();
    let fallback = urls[8].clone();
    let unknown: paxri_config::Url = "https://not-in-directory.invalid/".parse()?;
    assert!(!bulk.known_relay_urls(None).contains(&fallback));
    let offered = vec![first.clone(), fallback.clone(), fallback.clone(), unknown.clone()];
    assert_eq!(
        bulk.shared_relay_urls(&offered, None),
        vec![first.clone(), fallback.clone(), unknown.clone()],
        "one shared node must not suppress the peer's remaining fallbacks",
    );

    let routes = Routes::with_networks(vec![Network {
        id: 2,
        addresses: vec!["192.0.2.2".parse()?],
        dns: vec![],
        transport: NetworkTransport::Ethernet,
        default: false,
    }]);
    let interface = routes.candidates()[0].clone();
    interface.record_node(first.clone(), Reachability::Failed);
    interface.record_node(fallback.clone(), Reachability::Reachable(Some(Duration::from_millis(10))));
    let ranked = bulk.shared_relay_urls(&offered, Some(&interface));
    assert_eq!(ranked.first(), Some(&fallback));
    assert_eq!(ranked.last(), Some(&first));

    // The expanded list only supplies candidates: the unchanged dial guard still
    // rejects a URL supplied solely by the control frame.
    assert!(crate::gateway::aux_relay::allowed_url(&ep, peer, &rows, &fallback).await);
    assert!(!crate::gateway::aux_relay::allowed_url(&ep, peer, &rows, &unknown).await);
    ep.close().await;
    Ok(())
}

#[test]
fn distinct_paths_covers_direct_turn_and_relay_across_physical_interfaces() {
    let wifi: IpAddr = "192.168.1.10".parse().unwrap();
    let cell: IpAddr = "100.64.2.5".parse().unwrap();
    let server: IpAddr = "203.0.113.10".parse().unwrap();
    let server_alt: IpAddr = "203.0.113.11".parse().unwrap();

    let p_wifi = PathIdentity::Direct {
        local_if: Some(1),
        local_ip: Some(wifi),
        remote: server,
    };
    let p_wifi_dup = PathIdentity::Direct {
        local_if: Some(1),
        local_ip: Some(wifi),
        remote: server,
    };
    let p_cell_same_remote = PathIdentity::Direct {
        local_if: Some(2),
        local_ip: Some(cell),
        remote: server,
    };
    let p_unknown_local = PathIdentity::Direct {
        local_if: None,
        local_ip: None,
        remote: server,
    };
    let p_other_remote = PathIdentity::Direct {
        local_if: Some(1),
        local_ip: Some(wifi),
        remote: server_alt,
    };

    // Direct + Direct
    assert!(!distinct_paths(&p_wifi, &p_wifi_dup));
    assert!(!distinct_paths(&p_wifi, &p_unknown_local));
    assert!(distinct_paths(&p_wifi, &p_cell_same_remote));
    assert!(distinct_paths(&p_wifi, &p_other_remote));

    // TURN + TURN across different physical interfaces (even same TURN URL)
    let turn_url: paxri_config::Url = "turn:relay.example:3478".parse().unwrap();
    let turn_addr_a = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
        crate::gateway::turn::ID,
        &[1u8; 22],
    ));
    let turn_addr_b = TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
        crate::gateway::turn::ID,
        &[2u8; 22],
    ));
    let turn_wifi = PathIdentity::Turn {
        local_if: Some(1),
        local_ip: Some(wifi),
        carrier: Some(turn_url.clone()),
        remote: turn_addr_a.clone(),
    };
    let turn_cell = PathIdentity::Turn {
        local_if: Some(2),
        local_ip: Some(cell),
        carrier: Some(turn_url.clone()),
        remote: turn_addr_b.clone(),
    };
    let turn_same_remote_same_if = PathIdentity::Turn {
        local_if: Some(1),
        local_ip: Some(wifi),
        carrier: Some(turn_url),
        remote: turn_addr_a,
    };
    assert!(distinct_paths(&turn_wifi, &turn_cell));
    assert!(!distinct_paths(&turn_wifi, &turn_same_remote_same_if));
    // Direct + TURN
    assert!(distinct_paths(&p_wifi, &turn_cell));

    // Relay + Relay across different physical interfaces (even same Relay URL)
    let relay_url: paxri_config::Url = "https://relay.example/".parse().unwrap();
    let relay_primary = PathIdentity::Relay {
        local_if: Some(1),
        local_ip: Some(wifi),
        url: Some(relay_url.clone()),
        remote: TransportAddr::Relay("https://relay.example/".parse().unwrap()),
    };
    let relay_aux_cell = PathIdentity::Relay {
        local_if: Some(2),
        local_ip: Some(cell),
        url: Some(relay_url.clone()),
        remote: TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            crate::gateway::aux_relay::ID,
            &[3u8; 48],
        )),
    };
    let relay_primary_dup = PathIdentity::Relay {
        local_if: Some(1),
        local_ip: Some(wifi),
        url: Some(relay_url),
        remote: TransportAddr::Relay("https://relay.example/".parse().unwrap()),
    };
    assert!(distinct_paths(&relay_primary, &relay_aux_cell));
    assert!(!distinct_paths(&relay_primary, &relay_primary_dup));
    // Direct + Relay
    assert!(distinct_paths(&p_wifi, &relay_aux_cell));
}

#[test]
fn classified_cooldowns_bound_backoff_and_skip_preemption() {
    assert_eq!(FailureKind::Preempted.cooldown(1), Duration::ZERO);
    assert_eq!(
        FailureKind::TransientTimeout.cooldown(1),
        Duration::from_secs(10)
    );
    assert_eq!(
        FailureKind::TransientTimeout.cooldown(2),
        Duration::from_secs(20)
    );
    assert_eq!(
        FailureKind::TransientTimeout.cooldown(10),
        Duration::from_secs(60)
    );
    assert_eq!(
        FailureKind::NoSecondaryInterface.cooldown(1),
        Duration::from_secs(30)
    );
    assert_eq!(
        FailureKind::NoSecondaryInterface.cooldown(4),
        Duration::from_secs(300)
    );
    assert!(FailureKind::NoSecondaryInterface.clears_on_topology_change());
    assert!(FailureKind::NoCandidates.clears_on_topology_change());
    assert!(!FailureKind::TransientTimeout.clears_on_topology_change());
}

#[test]
fn secondary_prepare_requires_an_identifiable_primary_or_default() {
    assert!(
        !permits_secondary_prepare(None, None),
        "an unknown primary cannot identify independent secondary capacity"
    );
    assert!(
        permits_secondary_prepare(Some(10), None),
        "a known primary allows requesting a second interface even before it exists"
    );
    assert!(
        permits_secondary_prepare(None, Some(10)),
        "one known default Wi-Fi interface may wake sleeping cellular"
    );
}

#[tokio::test]
async fn bypass_permission_never_reuses_the_only_physical_interface_as_secondary() -> Result<()> {
    use crate::gateway::egress::{Network, NetworkTransport, Routes};
    let endpoint = state_test_endpoint().await?;
    let primary = Network {
        id: 10,
        addresses: vec!["192.0.2.10".parse().unwrap()],
        dns: vec![],
        transport: NetworkTransport::Wifi,
        default: true,
    };
    let secondary = Network {
        id: 20,
        addresses: vec!["198.51.100.20".parse().unwrap()],
        dns: vec![],
        transport: NetworkTransport::Cellular,
        default: false,
    };
    let routes = Routes::with_networks(vec![primary.clone()]);
    let mut bulk = test_bulk(endpoint.clone()).await;
    let unique = Arc::get_mut(&mut bulk).unwrap();
    unique.multi_routes = routes.clone();
    unique.allow_primary_bypass = true;
    assert!(bulk.secondary_interfaces(Some(10)).is_empty());
    assert!(bulk.secondary_interfaces(None).is_empty());

    routes.replace(vec![primary.clone(), secondary.clone()]);
    assert_eq!(
        bulk.secondary_interfaces(Some(10))
            .iter()
            .map(|c| c.network.id)
            .collect::<Vec<_>>(),
        vec![20]
    );
    assert_eq!(
        bulk.secondary_interfaces(None)
            .iter()
            .map(|c| c.network.id)
            .collect::<Vec<_>>(),
        vec![20]
    );
    assert!(
        bulk.secondary_interfaces(Some(999)).is_empty(),
        "unknown active primary cannot be assumed to use a different interface"
    );

    let mut no_default_primary = primary;
    no_default_primary.default = false;
    routes.replace(vec![no_default_primary, secondary]);
    assert!(
        bulk.secondary_interfaces(None).is_empty(),
        "bypass permission does not replace a missing primary identity"
    );
    endpoint.close().await;
    Ok(())
}

#[test]
fn carrier_convergence_detects_bound_interface_overlap_without_breaking_single_nic_peer() {
    let relay_url: paxri_config::Url = "https://relay.example/".parse().unwrap();
    let wifi_primary = PathIdentity::Relay {
        local_if: Some(10),
        local_ip: None,
        url: Some(relay_url.clone()),
        remote: TransportAddr::Relay("https://relay.example/".parse().unwrap()),
    };
    let cell_primary = PathIdentity::Relay {
        local_if: Some(20),
        local_ip: None,
        url: Some(relay_url.clone()),
        remote: TransportAddr::Relay("https://relay.example/".parse().unwrap()),
    };
    let aux_cell = PathIdentity::Relay {
        local_if: Some(20),
        local_ip: None,
        url: Some(relay_url.clone()),
        remote: TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            crate::gateway::aux_relay::ID,
            &[4u8; 48],
        )),
    };
    // Multihomed peer bound aux to interface 20: distinct while primary is on Wi-Fi (10),
    // immediately converges if Wi-Fi drops and primary moves onto cellular (20).
    assert!(!carrier_converged(&wifi_primary, &aux_cell, Some(20)));
    assert!(carrier_converged(&cell_primary, &aux_cell, Some(20)));

    let direct = PathIdentity::Direct {
        local_if: Some(20),
        local_ip: None,
        remote: "198.51.100.10".parse().unwrap(),
    };
    let carrier = AuxCarrier::Direct { secondary_if: Some(20) };
    assert!(!carrier_converged(&wifi_primary, &direct, carrier.bound_local_if()));
    assert!(carrier_converged(&cell_primary, &direct, carrier.bound_local_if()));
    let migrated = PathIdentity::Direct {
        local_if: Some(20),
        local_ip: None,
        remote: "198.51.100.11".parse().unwrap(),
    };
    assert!(carrier_converged(&migrated, &direct, carrier.bound_local_if()));
    let responder = AuxCarrier::Direct { secondary_if: None };
    assert!(!carrier_converged(&migrated, &direct, responder.bound_local_if()));

    // Single-NIC peer did not bind aux to a secondary NIC (`bound_local_if = None`):
    // stays distinct against its own primary because the remote peer provides the second NIC.
    let win_primary = PathIdentity::Relay {
        local_if: Some(1),
        local_ip: None,
        url: Some(relay_url.clone()),
        remote: TransportAddr::Relay("https://relay.example/".parse().unwrap()),
    };
    let win_aux = PathIdentity::Relay {
        local_if: Some(1),
        local_ip: None,
        url: Some(relay_url),
        remote: TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            crate::gateway::aux_relay::ID,
            &[5u8; 48],
        )),
    };
    assert!(!carrier_converged(&win_primary, &win_aux, None));

    let turn_url: paxri_config::Url = "turn:relay.example:3478".parse().unwrap();
    let turn_primary = PathIdentity::Turn {
        local_if: Some(20),
        local_ip: None,
        carrier: Some(turn_url.clone()),
        remote: TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            crate::gateway::turn::ID,
            &[6u8; 22],
        )),
    };
    let turn_aux = PathIdentity::Turn {
        local_if: Some(20),
        local_ip: None,
        carrier: Some(turn_url),
        remote: TransportAddr::Custom(iroh_base::CustomAddr::from_parts(
            crate::gateway::turn::ID,
            &[7u8; 22],
        )),
    };
    // Different TURN allocations still converge after primary moves to the NIC
    // explicitly retained by the auxiliary allocation.
    assert!(carrier_converged(&turn_primary, &turn_aux, Some(20)));
    assert!(!carrier_converged(&wifi_primary, &turn_aux, Some(20)));
    // With no explicit binding, a single-NIC responder can use its peer's second NIC.
    assert!(!carrier_converged(&turn_primary, &turn_aux, None));
}

async fn test_bulk(endpoint: Endpoint) -> Arc<Bulk> {
    let (tx, _rx) = mpsc::channel(4);
    let (_relay_tx, relay_rx) = watch::channel(Vec::new());
    Arc::new(Bulk::new(
        true,
        endpoint,
        tx,
        Arc::new(Semaphore::new(4)),
        Arc::new(Semaphore::new(2)),
        None,
        None,
        None,
        crate::gateway::egress::Routes::default(),
        false,
        relay_rx,
    ))
}

#[tokio::test]
async fn state_machine_arbitrates_simultaneous_attempts_without_toctou_or_preemption_cooldown()
-> Result<()> {
    use iroh::{
        RelayMode,
        endpoint::{PortmapperConfig, presets},
    };
    let bind = || async {
        Ok::<_, anyhow::Error>(
            Endpoint::builder(presets::Minimal)
                .bind_addr((Ipv4Addr::LOCALHOST, 0))?
                .relay_mode(RelayMode::Disabled)
                .portmapper_config(PortmapperConfig::Disabled)
                .bind()
                .await?,
        )
    };
    let (ep1, ep2) = tokio::try_join!(bind(), bind())?;
    let (small_ep, large_ep) = if ep1.id() < ep2.id() {
        (ep1, ep2)
    } else {
        (ep2, ep1)
    };
    let small = test_bulk(small_ep.clone()).await;
    let large = test_bulk(large_ep.clone()).await;
    let journal = ConnectionLog::detached();

    // 1. Smaller EndpointId keeps outgoing priority and rejects simultaneous inbound.
    let (small_out_id, small_cancel_rx) = small.begin_outgoing().unwrap();
    let small_guard = PhaseGuard::new(small.clone(), small_out_id, false);
    assert!(matches!(
        small.begin_inbound(large_ep.id(), &journal),
        Err(InboundReject::SimultaneousLost)
    ));
    assert!(!*small_cancel_rx.borrow());
    assert!(matches!(small.begin_outgoing(), Err(DelegateReject::Busy)));
    drop(small_guard);

    // 2. Larger EndpointId yields outgoing to inbound atomically: cancels outgoing,
    //    blocks new outgoing during AcceptingInbound, and dropping the preempted outgoing
    //    guard neither clobbers AcceptingInbound nor applies a cooldown.
    let (large_out_id, large_cancel_rx) = large.begin_outgoing().unwrap();
    let mut large_out_guard = PhaseGuard::new(large.clone(), large_out_id, false);
    let (large_in_id, _handoff) = large
        .begin_inbound(small_ep.id(), &journal)
        .expect("larger EndpointId must yield to smaller peer's inbound");
    assert!(
        *large_cancel_rx.borrow(),
        "preempted outgoing must be cancelled"
    );
    assert!(large.is_accepting_inbound());
    assert!(matches!(large.begin_outgoing(), Err(DelegateReject::Busy)));

    let large_in_guard = PhaseGuard::new(large.clone(), large_in_id, true);
    large_out_guard.set_failure(FailureKind::Preempted);
    drop(large_out_guard);
    // AcceptingInbound remains intact and outgoing cooldown stays unset.
    assert!(large.is_accepting_inbound());
    {
        let state = large.state.lock().expect("bulk state");
        assert!(state.cooldown_until.is_none());
        assert_eq!(state.consecutive_failures, 0);
    }
    drop(large_in_guard);
    assert!(!large.is_accepting_inbound());

    small_ep.close().await;
    large_ep.close().await;
    Ok(())
}

#[tokio::test]
async fn topology_cooldown_survives_removal_and_default_changes_until_new_binding() -> Result<()> {
    use crate::gateway::egress::{Network, NetworkTransport, Routes};
    let (ep, peer) = tokio::try_join!(state_test_endpoint(), state_test_endpoint())?;
    let journal = ConnectionLog::detached();
    let network = |id, ip: &str, default, transport| Network {
        id,
        addresses: vec![ip.parse().unwrap()],
        dns: vec![],
        transport,
        default,
    };
    let wifi = network(10, "192.0.2.10", true, NetworkTransport::Wifi);
    let cellular = network(20, "198.51.100.20", false, NetworkTransport::Cellular);
    let ethernet = network(30, "203.0.113.30", false, NetworkTransport::Ethernet);

    for kind in [FailureKind::NoSecondaryInterface, FailureKind::NoCandidates] {
        let routes = Routes::with_networks(vec![wifi.clone(), cellular.clone()]);
        let mut bulk = test_bulk(ep.clone()).await;
        Arc::get_mut(&mut bulk).unwrap().multi_routes = routes.clone();

        let (outgoing, _) = bulk.begin_outgoing().unwrap();
        bulk.finish_attempt_failed(outgoing, false, kind);
        let (inbound, _lease) = bulk.begin_inbound(peer.id(), &journal).unwrap();
        bulk.finish_attempt_failed(inbound, true, kind);

        let mut nondefault_wifi = wifi.clone();
        nondefault_wifi.default = false;
        for topology in [
            vec![wifi.clone()],
            vec![nondefault_wifi.clone()],
            vec![wifi.clone(), cellular.clone()],
        ] {
            routes.replace(topology);
            bulk.on_topology_changed(&journal);
            assert!(matches!(
                bulk.begin_outgoing(),
                Err(DelegateReject::CoolingDown)
            ));
            assert!(matches!(
                bulk.begin_inbound(peer.id(), &journal),
                Err(InboundReject::CoolingDown)
            ));
            let state = bulk.state.lock().unwrap();
            assert_eq!(state.cooldown_kind, Some(kind));
            assert_eq!(state.inbound_cooldown_kind, Some(kind));
            assert_eq!(state.consecutive_failures, 1);
        }

        // A genuinely new binding gives both sides a new candidate to try.
        routes.replace(vec![wifi.clone(), ethernet.clone()]);
        bulk.on_topology_changed(&journal);
        let (id, _) = bulk
            .begin_outgoing()
            .expect("new NIC clears outgoing candidate backoff");
        bulk.finish_attempt_failed(id, false, FailureKind::Preempted);
        let (id, _lease) = bulk
            .begin_inbound(peer.id(), &journal)
            .expect("new NIC clears inbound candidate backoff");
        bulk.finish_attempt_failed(id, true, FailureKind::Preempted);
    }

    // New candidates do not cancel transient network-error backoff.
    let routes = Routes::with_networks(vec![wifi.clone()]);
    let mut bulk = test_bulk(ep.clone()).await;
    Arc::get_mut(&mut bulk).unwrap().multi_routes = routes.clone();
    let (id, _) = bulk.begin_outgoing().unwrap();
    bulk.finish_attempt_failed(id, false, FailureKind::TransientTimeout);
    routes.replace(vec![wifi, ethernet]);
    bulk.on_topology_changed(&journal);
    assert!(matches!(
        bulk.begin_outgoing(),
        Err(DelegateReject::CoolingDown)
    ));
    ep.close().await;
    peer.close().await;
    Ok(())
}

#[tokio::test]
async fn rejected_or_stale_attempts_preserve_current_ownership_and_backoff() -> Result<()> {
    let (ep1, ep2) = tokio::try_join!(state_test_endpoint(), state_test_endpoint())?;
    let (small_ep, large_ep) = if ep1.id() < ep2.id() {
        (ep1, ep2)
    } else {
        (ep2, ep1)
    };
    let bulk = test_bulk(large_ep.clone()).await;
    let journal = ConnectionLog::detached();

    let (old_id, _cancel) = bulk.begin_outgoing().unwrap();
    let old_guard = PhaseGuard::new(bulk.clone(), old_id, false);
    let (inbound_id, _lease) = bulk.begin_inbound(small_ep.id(), &journal).unwrap();
    assert!(matches!(
        bulk.begin_inbound(small_ep.id(), &journal),
        Err(InboundReject::InboundBusy)
    ));
    // Dropping a preempted task with its default timeout outcome cannot clobber its successor.
    drop(old_guard);
    {
        let state = bulk.state.lock().unwrap();
        assert_eq!(state.phase.attempt_id(), Some(inbound_id));
        assert!(state.cooldown_until.is_none());
        assert!(state.inbound_cooldown_until.is_none());
        assert_eq!(state.consecutive_failures, 0);
    }

    bulk.finish_attempt_failed(inbound_id, true, FailureKind::Preempted);
    let (next_id, _lease) = bulk.begin_inbound(small_ep.id(), &journal).unwrap();
    bulk.finish_attempt_failed(inbound_id, true, FailureKind::NoCandidates);
    {
        let state = bulk.state.lock().unwrap();
        assert_eq!(state.phase.attempt_id(), Some(next_id));
        assert!(state.inbound_cooldown_until.is_none());
    }

    bulk.finish_attempt_failed(next_id, true, FailureKind::NoCandidates);
    let deadline = bulk.state.lock().unwrap().inbound_cooldown_until;
    bulk.finish_attempt_failed(old_id, false, FailureKind::TransientTimeout);
    {
        let state = bulk.state.lock().unwrap();
        assert!(matches!(state.phase, Phase::Idle));
        assert_eq!(state.inbound_cooldown_until, deadline);
        assert_eq!(state.inbound_cooldown_kind, Some(FailureKind::NoCandidates));
        assert!(state.cooldown_until.is_none());
    }

    small_ep.close().await;
    large_ep.close().await;
    Ok(())
}

#[tokio::test]
async fn delegation_owns_the_slot_until_inbound_handoff_regardless_of_endpoint_order() -> Result<()>
{
    let (ep1, ep2) = tokio::try_join!(state_test_endpoint(), state_test_endpoint())?;
    for (local, peer) in [(&ep1, &ep2), (&ep2, &ep1)] {
        let bulk = test_bulk(local.clone()).await;
        let journal = ConnectionLog::detached();
        let (id, cancel) = bulk.begin_delegating().unwrap();
        let guard = PhaseGuard::new(bulk.clone(), id, false);

        assert!(matches!(bulk.begin_delegating(), Err(DelegateReject::Busy)));
        assert!(matches!(bulk.begin_outgoing(), Err(DelegateReject::Busy)));
        let (inbound_id, _lease) = bulk.begin_inbound(peer.id(), &journal).unwrap();
        assert!(
            *cancel.borrow(),
            "inbound handoff must wake the delegation task"
        );

        // The delegate reply (or its timeout) may arrive after inbound won the slot.
        drop(guard);
        {
            let state = bulk.state.lock().expect("bulk state");
            assert_eq!(state.phase.attempt_id(), Some(inbound_id));
            assert!(state.cooldown_until.is_none());
        }
        bulk.finish_attempt_failed(inbound_id, true, FailureKind::Preempted);

        // Cancellation before any inbound handoff releases the slot and applies
        // the same bounded transient backoff as an ordinary setup failure.
        let (id, _cancel) = bulk.begin_delegating().unwrap();
        drop(PhaseGuard::new(bulk.clone(), id, false));
        assert!(matches!(
            bulk.begin_delegating(),
            Err(DelegateReject::CoolingDown)
        ));
        let state = bulk.state.lock().expect("bulk state");
        assert!(matches!(state.phase, Phase::Idle));
        assert_eq!(state.cooldown_kind, Some(FailureKind::TransientTimeout));
        assert_eq!(state.consecutive_failures, 1);
    }
    ep1.close().await;
    ep2.close().await;
    Ok(())
}

#[tokio::test]
async fn observing_a_closed_active_link_preserves_retirement_backoff() -> Result<()> {
    let (local, peer, link, _peer_conn) = state_test_link().await?;
    link.conn.close(0u32.into(), b"test closed auxiliary");
    assert!(link.conn.close_reason().is_some());
    let journal = ConnectionLog::detached();

    // Any observer may discover closure before the link task gets to retire it.
    // Every entry point must preserve the same backoff when clearing Active.
    for observer in ["live", "outgoing", "delegating", "inbound"] {
        let bulk = test_bulk(local.clone()).await;
        bulk.state.lock().expect("bulk state").phase = Phase::Active(link.clone());
        bulk.has_live_link.store(true, Ordering::Release);
        match observer {
            "live" => assert!(bulk.live().is_none()),
            "outgoing" => assert!(matches!(
                bulk.begin_outgoing(),
                Err(DelegateReject::CoolingDown)
            )),
            "delegating" => assert!(matches!(
                bulk.begin_delegating(),
                Err(DelegateReject::CoolingDown)
            )),
            "inbound" => assert!(matches!(
                bulk.begin_inbound(peer.id(), &journal),
                Err(InboundReject::CoolingDown)
            )),
            _ => unreachable!(),
        }
        {
            let state = bulk.state.lock().expect("bulk state");
            assert!(matches!(state.phase, Phase::Idle), "{observer}");
            assert!(
                state.retired_at.is_some(),
                "{observer} lost retirement time"
            );
        }
        assert!(!bulk.has_live_link.load(Ordering::Acquire));
        assert!(matches!(
            bulk.begin_outgoing(),
            Err(DelegateReject::CoolingDown)
        ));
        assert!(matches!(
            bulk.begin_inbound(peer.id(), &journal),
            Err(InboundReject::CoolingDown)
        ));
        bulk.state.lock().expect("bulk state").retired_at =
            Some(Instant::now() - RETIRE_COOLDOWN - Duration::from_millis(1));
        let (id, _cancel) = bulk
            .begin_outgoing()
            .expect("retirement backoff must expire");
        bulk.finish_attempt_failed(id, false, FailureKind::Preempted);
    }
    local.close().await;
    peer.close().await;
    Ok(())
}

#[tokio::test]
async fn auxiliary_draining_preserves_existing_data_and_rejects_new_streams() -> Result<()> {
    let (local, peer, link, peer_conn) = state_test_link().await?;
    let existing = link
        .lease(StreamKind::Files)
        .expect("fresh link accepts stream");
    let (mut tx, _rx) = link.conn.open_bi().await?;
    tx.write_all(b"before").await?;
    let (_peer_tx, mut peer_rx) = peer_conn.accept_bi().await?;
    let mut bytes = [0; 6];
    peer_rx.read_exact(&mut bytes).await?;
    assert_eq!(&bytes, b"before");

    // A long-lived active stream is not retired on a fixed measurement lifetime.
    link.usage.lock().unwrap().idle_since = Instant::now() - Duration::from_secs(180);
    assert!(!link.retire_if_idle(false));
    drop(
        link.lease(StreamKind::Files)
            .expect("active link has no score expiry"),
    );

    assert!(
        !link.retire_if_idle(true),
        "convergence must drain existing leases"
    );
    assert!(link.lease(StreamKind::Files).is_none());
    assert!(link.conn.close_reason().is_none());
    tx.write_all(b"after!").await?;
    peer_rx.read_exact(&mut bytes).await?;
    assert_eq!(
        &bytes, b"after!",
        "existing data survives the draining transition"
    );
    assert!(!link.retire_if_idle(false), "draining remains sticky");
    drop(existing);
    assert!(
        link.retire_if_idle(false),
        "retire only after the last existing stream ends"
    );
    local.close().await;
    peer.close().await;
    Ok(())
}

#[tokio::test]
async fn auxiliary_idle_retirement_rejects_new_leases() -> Result<()> {
    let (local, peer, link, _peer_conn) = state_test_link().await?;
    link.usage.lock().unwrap().idle_since = Instant::now() - IDLE - Duration::from_millis(1);
    assert!(link.retire_if_idle(false));
    assert!(link.lease(StreamKind::Files).is_none());
    local.close().await;
    peer.close().await;
    Ok(())
}

#[tokio::test]
async fn auxiliary_outgoing_admission_counts_inbound_load_and_paces_each_sample() -> Result<()> {
    let (local, peer, link, _peer_conn) = state_test_link().await?;
    let incoming = link.lease(StreamKind::Files).expect("incoming lease");
    assert!(
        link.lease_when_ready(StreamKind::Files, Some(FileDirection::Upload))
            .is_none()
    );

    {
        let mut usage = link.usage.lock().unwrap();
        usage.peer.observe(Instant::now(), Default::default());
        usage.load.observe(Instant::now(), false, false);
    }
    let outgoing = link
        .lease_when_ready(StreamKind::Files, Some(FileDirection::Upload))
        .expect("fresh unpressured feedback admits one stream");
    assert!(
        link.lease_when_ready(StreamKind::Files, Some(FileDirection::Download))
            .is_none()
    );
    link.usage
        .lock()
        .unwrap()
        .load
        .observe(Instant::now(), true, false);
    assert!(
        link.lease_when_ready(StreamKind::Files, Some(FileDirection::Upload))
            .is_none()
    );
    assert!(
        link.lease_when_ready(StreamKind::ForwardedTcp, None)
            .is_none()
    );
    let download = link
        .lease_when_ready(StreamKind::Files, Some(FileDirection::Download))
        .expect("TX-only pressure still permits one download");
    assert_eq!(link.usage.lock().unwrap().total(), 3);

    drop((incoming, outgoing, download));
    local.close().await;
    peer.close().await;
    Ok(())
}

async fn state_test_link() -> Result<(Endpoint, Endpoint, Arc<Link>, Connection)> {
    let (local, peer) = tokio::try_join!(state_test_endpoint(), state_test_endpoint())?;
    peer.set_alpns(vec![PROTOCOL.to_vec()]);
    let (conn, peer_conn) = timeout(Duration::from_secs(5), async {
        tokio::try_join!(
            async { Ok::<_, anyhow::Error>(local.connect(peer.addr(), PROTOCOL).await?) },
            async { Ok::<_, anyhow::Error>(peer.accept().await.context("peer closed")?.await?) }
        )
    })
    .await??;
    let address = conn
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .context("selected auxiliary path")?
        .remote_addr()
        .clone();
    let owner = test_bulk(local.clone()).await;
    let identity = owner.path_identity(peer.id(), &address, None);
    #[cfg(target_os = "android")]
    let secondary_lease = None;
    #[cfg(not(target_os = "android"))]
    let secondary_lease = ();
    let link = Arc::new(Link {
        conn: conn.clone(),
        address,
        identity,
        since: 0,
        telemetry: Arc::default(),
        usage: Mutex::new(Usage {
            streams: BTreeMap::new(),
            idle_since: Instant::now(),
            draining: false,
            load: Default::default(),
            peer: Default::default(),
        }),
        _carrier: AuxCarrier::Direct { secondary_if: None },
        _secondary_lease: secondary_lease,
    });
    Ok((local, peer, link, peer_conn))
}

async fn state_test_endpoint() -> Result<Endpoint> {
    use iroh::{
        RelayMode,
        endpoint::{PortmapperConfig, presets},
    };
    Ok(Endpoint::builder(presets::Minimal)
        .bind_addr((Ipv4Addr::LOCALHOST, 0))?
        .relay_mode(RelayMode::Disabled)
        .portmapper_config(PortmapperConfig::Disabled)
        .bind()
        .await?)
}
