//! Revoke locally before contacting the other gateway. The pending notice survives restarts.
use super::{Gateway, Listener, pairing::random_id};
use anyhow::{Context, Result, ensure};
use paxri_config::PendingUnpair;
use paxri_control::Status;
use paxri_native::gateway::pairing::{UnpairAck, matches_pairing_generation};
use paxri_native::gateway::unpair::{self, Delivery};
use std::{collections::BTreeSet, sync::Arc};
use tokio::{sync::Mutex, task::JoinSet, time::Instant};

async fn stop_listeners(listeners: Vec<Listener>) {
    let mut stopping = JoinSet::new();
    for listener in listeners {
        stopping.spawn(listener.stop());
    }
    while stopping.join_next().await.is_some() {}
}

struct Revocation {
    id: String,
    pending: Option<PendingUnpair>,
    message: String,
}

async fn remove_identity<T>(
    gateway: &Mutex<Gateway>,
    select: impl FnOnce(&mut Gateway) -> Result<Option<(Revocation, T)>>,
) -> Result<Option<T>> {
    let removed = Gateway::update_config(
        gateway,
        |g| {
            // Select the identity and check its generation under the same config_io
            // guard that protects the subsequent settings write.
            let Some((revocation, result)) = select(g)? else {
                return Ok(None);
            };
            let id = revocation.id.as_str();
            let endpoint = id.parse()?;
            let aliases: BTreeSet<_> = g
                .config
                .peers
                .iter()
                .filter(|(_, p)| p.endpoint_id.eq_ignore_ascii_case(id))
                .map(|(name, _)| name.as_str())
                .collect();
            let rules: Vec<_> = g
                .config
                .forwards
                .iter()
                .filter(|(_, r)| aliases.contains(r.peer.as_str()))
                .map(|(name, _)| name.clone())
                .collect();
            let (text, config) = g.file.prepare_unpair(
                &aliases,
                &rules,
                revocation.pending.as_ref().map(|p| (id, p)),
            )?;
            Ok(Some((text, config, (endpoint, revocation, rules, result))))
        },
        |g, (endpoint, revocation, rules, result)| {
            g.transport.forget_peer(endpoint);
            if revocation.pending.is_some() {
                g.pairing.forget(&revocation.id);
            }
            g.pairing.message = Some(revocation.message);
            let listeners = rules
                .into_iter()
                .filter_map(|rule| g.listeners.remove(&rule))
                .collect();
            (listeners, result)
        },
    )
    .await?;
    let Some((listeners, result)) = removed else {
        return Ok(None);
    };
    stop_listeners(listeners).await;
    Ok(Some(result))
}

pub(super) async fn receive_unpair(
    gateway: &Mutex<Gateway>,
    id: &str,
    generation: Option<&str>,
) -> Result<UnpairAck> {
    let mut ack = UnpairAck::Cleared;
    remove_identity(gateway, |g| {
        // The same config_io guard orders a withdrawal before or after an approval write.
        g.pairing.withdraw(id, generation);
        let mut aliases = g
            .config
            .peers
            .iter()
            .filter(|(_, peer)| peer.endpoint_id.eq_ignore_ascii_case(id));
        let Some((name, first)) = aliases.next() else {
            return Ok(None);
        };
        let generations = std::iter::once(first)
            .chain(aliases.map(|(_, peer)| peer))
            .map(|peer| peer.pairing_id.as_deref());
        if !matches_pairing_generation(generation, generations) {
            ack = UnpairAck::NewerPairing;
            return Ok(None);
        }
        let display = g.peer_device_name(first).unwrap_or_else(|| name.clone());
        Ok(Some((
            Revocation {
                id: id.to_owned(),
                pending: None,
                message: format!("{display} unpaired from this device."),
            },
            (),
        )))
    })
    .await?;
    Ok(ack)
}

pub(super) async fn queue_withdrawal(
    gateway: &Mutex<Gateway>,
    id: &str,
    notice: PendingUnpair,
) -> Result<bool> {
    let queued = Gateway::update_config(
        gateway,
        |g| {
            if g.config.is_paired(id) || g.config.pending_unpairs.contains_key(id) {
                return Ok(None);
            }
            let (text, config) = g.file.prepare_unpair(&BTreeSet::new(), &[], Some((id, &notice)))?;
            Ok(Some((text, config, ())))
        },
        |_, ()| (),
    ).await?;
    Ok(queued.is_some())
}

async fn deliver(
    gateway: &Mutex<Gateway>,
    id: &str,
    notice: &PendingUnpair,
    expires: Instant,
) -> Result<()> {
    let transport = gateway.lock().await.transport.clone();
    let Some(delivery) = transport.deliver_pending_unpair(id, notice, expires).await? else {
        return Ok(());
    };
    Gateway::update_config(
        gateway,
        |g| {
            if !delivery.can_clear(notice, g.config.pending_unpairs.get(id), g.config.is_paired(id)) {
                return Ok(None);
            }
            let (text, config) = g.file.confirm_unpair(id)?;
            Ok(Some((text, config, ())))
        },
        |g, ()| {
            if let Delivery::Acknowledged(ack) = delivery
                && (g.pairing.message.is_none() || g.pairing.message == Some(result_message(&notice.name, None)))
            {
                g.pairing.message = Some(result_message(&notice.name, Some(ack)));
            }
        },
    ).await?;
    Ok(())
}

fn result_message(name: &str, ack: Option<UnpairAck>) -> String {
    match ack {
        Some(UnpairAck::Cleared) => format!("Unpaired {name} on both devices."),
        Some(UnpairAck::NewerPairing) => {
            format!("Removed the old pairing with {name}. The peer kept its newer pairing.")
        }
        None => format!("Unpaired {name} locally."),
    }
}

pub(super) async fn remove(
    gateway: &Mutex<Gateway>,
    selector: &str,
    expected_id: Option<&str>,
) -> Result<Status> {
    let name = remove_identity(gateway, |g| {
        let (name, peer) = g.config.resolve_peer(selector)?;
        let id = peer.endpoint_id.to_ascii_lowercase();
        ensure!(
            expected_id.is_none_or(|expected| expected.eq_ignore_ascii_case(&id)),
            "This device name now belongs to a different identity."
        );
        let notice = PendingUnpair {
            name: g.peer_device_name(peer).unwrap_or_else(|| name.clone()),
            ticket: g.transport.peer_ticket(name)?.to_string(),
            pairing_id: g
                .config
                .peers
                .values()
                .filter(|p| p.endpoint_id.eq_ignore_ascii_case(&id))
                .find_map(|p| p.pairing_id.clone()),
            request_id: random_id()?,
            expires_at_ms: Some(unpair::new_deadline_ms()),
        };
        let name = notice.name.clone();
        let revocation = Revocation {
            id,
            message: result_message(&name, None),
            pending: Some(notice),
        };
        Ok(Some((revocation, name)))
    })
    .await?
    .context("No device selected for unpairing")?;
    let mut status = Gateway::status_snapshot(gateway).await;
    status.pairing.message = Some(result_message(&name, None));
    Ok(status)
}

pub(super) async fn retry_pending(gateway: Arc<Mutex<Gateway>>) {
    let changes = gateway.lock().await.transport.subscribe_config();
    let gateway = &gateway;
    unpair::retry_pending(changes, |id, notice, expires| async move {
        let _ = deliver(gateway, &id, &notice, expires).await;
    }).await;
}
