use super::{Config, Gateway, SettingsFile, settings::PeerUpdate};
use anyhow::{Context, Result, ensure};
use paxri_control::{PAIRING_CODE_LIFETIME, PairingPeer, PairingStatus};
use paxri_core::connection::unix_time_ms;
use paxri_native::{
    EndpointTicket,
    gateway::{
        NativeTransport,
        pairing::{APPROVAL_TIMEOUT, Contact, Decision, Invitation, JoinRequest},
    },
};
use std::{collections::BTreeMap, sync::Arc};
use tokio::{
    sync::{Mutex, oneshot, watch},
    time::Instant,
};

pub(super) fn random_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("Generate pairing identifier: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn check_capacity(config: &Config, id: &str) -> Result<()> {
    let limit = config.gateway.limits.max_peers;
    ensure!(config.is_paired(id) || config.peers.len() < limit,
        "Paired device limit reached ({limit}). Unpair an existing device first.");
    Ok(())
}

pub(super) fn check_join(config: &Config, local: &str, issuer: &str) -> Result<()> {
    ensure!(local != issuer, "Cannot pair with this device");
    check_capacity(config, issuer)
}

pub(super) fn prepare_grant(
    file: &SettingsFile, config: &Config, peer: &Contact, request_id: &str,
) -> Result<(String, Config, String)> {
    let id = peer.id().to_string();
    check_capacity(config, &id)?;
    let alias = if let Some((name, _)) = config.peers.iter()
        .find(|(_, p)| p.endpoint_id.eq_ignore_ascii_case(&id))
    {
        name.clone()
    } else {
        let name = peer.name.trim();
        let mut alias = name.to_owned();
        for suffix in 2.. {
            if !config.peers.contains_key(&alias) { break; }
            alias = format!("{name}-{suffix}");
        }
        alias
    };
    let (text, next) = file.prepare_peer(
        &alias, &id, &peer.ticket.to_string(), Some(peer.platform), PeerUpdate::Pair(Some(request_id)),
    )?;
    Ok((text, next, alias))
}

struct PairingCode {
    ticket: EndpointTicket,
    token: String,
    expires_at_ms: i64,
    expires_at: Instant,
}

impl PairingCode {
    #[cfg(test)]
    fn new(ticket: EndpointTicket, token: String) -> Self {
        Self {
            ticket,
            token,
            expires_at_ms: unix_time_ms().saturating_add(PAIRING_CODE_LIFETIME.as_millis() as i64),
            expires_at: Instant::now() + PAIRING_CODE_LIFETIME,
        }
    }

    fn from_record(record: &paxri_config::file::InvitationRecord, transport: &crate::NativeTransport) -> Option<Self> {
        let remaining = record.expires_at_ms.checked_sub(unix_time_ms())?;
        if !(1..=PAIRING_CODE_LIFETIME.as_millis() as i64).contains(&remaining)
            || record.nonce.len() != 32 || !record.nonce.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let ticket: EndpointTicket = record.ticket.parse().ok()?;
        if ticket.endpoint_addr().id.to_string() != transport.id() { return None; }
        Some(Self {
            ticket, token: transport.invitation_token(record), expires_at_ms: record.expires_at_ms,
            expires_at: Instant::now() + std::time::Duration::from_millis(remaining as u64),
        })
    }

    fn valid(&self) -> bool {
        Instant::now() < self.expires_at && unix_time_ms() < self.expires_at_ms
    }
}

struct Pending {
    request_id: String,
    peer: Contact,
    expires_at: Instant,
    replies: Vec<oneshot::Sender<Decision>>,
}

impl Pending {
    fn reply(&mut self, decision: &Decision) {
        for reply in self.replies.drain(..) {
            let _ = reply.send(decision.clone());
        }
    }
}

struct Outgoing {
    id: String,
    cancel: Option<oneshot::Sender<()>>,
    result: PairingResult,
}

#[derive(Clone)]
pub(super) struct PairingResult(watch::Receiver<Option<Result<Option<String>, String>>>);

impl PairingResult {
    pub(super) async fn wait(mut self) -> Result<Option<String>> {
        let result = self.0.wait_for(Option::is_some).await.context("Pairing task stopped")?;
        result.as_ref().expect("completed pairing").clone().map_err(anyhow::Error::msg)
    }
}

#[derive(Default)]
pub(super) struct Pairings {
    code: Option<PairingCode>,
    pending: BTreeMap<String, Pending>,
    // A reconnect of the same request can recover its reply without another prompt.
    // None marks an expired wait. An approval write could still be finishing.
    replies: BTreeMap<(String, String), (Instant, Option<Decision>)>,
    outgoing: Option<Outgoing>,
    pub(super) message: Option<String>,
}

impl Pairings {
    fn prune(&mut self) {
        let now = Instant::now();
        self.replies.retain(|_, (until, _)| *until > now);
        self.pending.retain(|id, p| {
            if p.expires_at <= now {
                self.replies.insert(
                    (id.clone(), p.request_id.clone()), (now + APPROVAL_TIMEOUT, None),
                );
                return false;
            }
            p.replies.retain(|r| !r.is_closed());
            // The authenticated requester can reconnect after its scanned code has rotated.
            true
        });
    }

    fn visible_requests(&self) -> impl Iterator<Item = (&String, &Pending)> {
        self.pending.iter().filter(|(_, request)| !request.replies.is_empty())
    }

    pub(super) fn status(&mut self, config: &paxri_config::Config) -> PairingStatus {
        self.prune();
        let now = unix_time_ms();
        let code = self.code.as_ref().filter(|code| code.valid());
        PairingStatus {
            pending_unpairs: config
                .pending_unpairs
                .values()
                .filter(|notice| notice.expires_at_ms > now)
                .map(|p| p.name.clone())
                .collect(),
            code_expires_at_ms: code.map(|code| code.expires_at_ms),
            code: code.map(|code| Invitation::encode(&code.ticket.to_string(), &code.token)),
            incoming: self
                .visible_requests()
                .map(|(id, p)| PairingPeer {
                    request_id: p.request_id.clone(),
                    name: p.peer.name.clone(),
                    device_id: id.clone(),
                    platform: p.peer.platform,
                })
                .collect(),
            outgoing: self.outgoing.as_ref().map(|o| o.id.clone()),
            message: self.message.clone(),
        }
    }

    pub(super) fn receive(&mut self, incoming: JoinRequest) {
        self.prune();
        let JoinRequest {
            token,
            peer,
            expires_at,
            reply,
            request_id,
        } = incoming;
        let id = peer.id().to_string();
        // The peer ID is authenticated by the transport. An admitted request or
        // its cached reply survives an automatic rotation for this exact request ID.
        if let Some((_, decision)) = self.replies.get(&(id.clone(), request_id.clone())) {
            if let Some(decision) = decision {
                let _ = reply.send(decision.clone());
            }
            return;
        }
        if expires_at <= Instant::now() {
            return;
        }
        if let Some(pending) = self.pending.get_mut(&id)
            && pending.request_id == request_id
        {
            pending.replies.push(reply);
            return;
        }
        if !self.code.as_ref().is_some_and(|code| code.valid() && code.token == token) {
            let _ = reply.send(Decision::Rejected(
                "Invalid or expired pairing code. Copy the current code from the other device.".into(),
            ));
            return;
        }
        if let Some(pending) = self.pending.get(&id)
            && !pending.replies.is_empty()
        {
            let _ = reply.send(Decision::Rejected(
                "A request from this device is already pending".into(),
            ));
            return;
        }
        if !self.pending.contains_key(&id)
            && self.pending.len() >= paxri_config::limits::DEFAULT_MAX_PENDING_PAIRINGS
        {
            let disconnected = self.pending.iter()
                .find(|(_, p)| p.replies.is_empty())
                .map(|(id, _)| id.clone());
            if let Some(id) = disconnected {
                self.pending.remove(&id);
            } else {
                let _ = reply.send(Decision::Rejected(
                    "Too many pending pairing requests. Try again shortly.".into(),
                ));
                return;
            }
        }
        self.pending.insert(id, Pending {
            request_id,
            peer,
            expires_at,
            replies: vec![reply],
        });
    }

    pub(super) fn forget(&mut self, id: &str) {
        if let Some(mut request) = self.pending.remove(id) {
            request.reply(&Decision::Rejected("Device unpaired".into()));
        }
        self.replies.retain(|(peer, _), _| peer != id);
        if self
            .outgoing
            .as_ref()
            .is_some_and(|request| request.id == id)
        {
            let _ = self.cancel();
        }
    }

    pub(super) fn cancel(&mut self) -> Result<PairingResult> {
        let outgoing = self.outgoing.as_mut().context("No outgoing pairing request")?;
        let signal = outgoing.cancel.take().context("Pairing cancellation already requested")?;
        signal.send(()).map_err(|_| anyhow::anyhow!("The pairing decision has already been received"))?;
        Ok(outgoing.result.clone())
    }

    pub(super) fn finish_on_shutdown(&mut self) -> Option<PairingResult> {
        let outgoing = self.outgoing.as_mut()?;
        if let Some(signal) = outgoing.cancel.take() { let _ = signal.send(()); }
        Some(outgoing.result.clone())
    }

    pub(super) fn withdraw(&mut self, id: &str, generation: Option<&str>) {
        let Some(generation) = generation else { return };
        if self.pending.get(id).is_some_and(|p| p.request_id == generation) {
            self.pending.remove(id);
        }
        self.replies.remove(&(id.to_owned(), generation.to_owned()));
    }

    fn answer(&mut self, id: &str, generation: &str, decision: Decision) {
        if self.pending.get(id).is_some_and(|p| p.request_id == generation)
            && let Some(mut pending) = self.pending.remove(id)
        {
            pending.reply(&decision);
        }
        self.replies.insert(
            (id.to_owned(), generation.to_owned()),
            (Instant::now() + APPROVAL_TIMEOUT, Some(decision)),
        );
    }

    fn resolve_pending(
        &self,
        selector: &str,
        request_id: Option<&str>,
    ) -> Result<(&str, &Pending)> {
        let (id, pending) =
            paxri_config::peer_id::resolve_id(self.visible_requests(), selector, |p| &p.peer.name)?;
        ensure!(
            request_id.is_none_or(|r| r == pending.request_id),
            "This pairing request is no longer pending"
        );
        Ok((id.as_str(), pending))
    }
}

impl Gateway {
    pub(super) async fn ensure_invitation(gateway: &Mutex<Self>, refresh: bool) -> Result<()> {
        // Resident status requests can sample again on the next IPC call.
        Self::ensure_invitation_with(gateway, refresh, async |transport, direct_only| {
            transport.prefer_home_relay(direct_only).await;
            Ok(transport.current_ticket())
        }).await
    }

    pub(super) async fn ensure_invitation_with(
        gateway: &Mutex<Self>, refresh: bool,
        first_ticket: impl AsyncFnOnce(&NativeTransport, bool) -> Result<EndpointTicket>,
    ) -> Result<()> {
        if !refresh && gateway.lock().await.pairing.code.as_ref().is_some_and(PairingCode::valid) {
            return Ok(());
        }
        // Serialize rotation with other issuers and approval writes; keep the gateway
        // mutex available to the networking tasks while SQLite or relay discovery runs.
        let _io = super::lock_config_io(gateway).await;
        let (transport, path, direct_only, previous) = {
            let g = gateway.lock().await;
            if !refresh && g.pairing.code.as_ref().is_some_and(PairingCode::valid) {
                return Ok(());
            }
            (g.transport.clone(), g.file.path.clone(), g.direct_only || g.config.native.configured_relays() == Some(&[]),
                g.pairing.code.as_ref().map(|code| code.ticket.clone()))
        };
        if previous.is_none() && !refresh {
            let profile = path.clone();
            let saved = tokio::task::spawn_blocking(move || paxri_config::file::saved_invitation(&profile)).await??;
            if let Some(code) = saved.as_ref().and_then(|r| PairingCode::from_record(r, &transport)) {
                gateway.lock().await.pairing.code = Some(code);
                return Ok(());
            }
        }
        let ticket = match previous {
            Some(old) => {
                let current = transport.current_ticket();
                if current.endpoint_addr().is_empty() { old } else { current }
            }
            None => first_ticket(&transport, direct_only).await?,
        };
        ensure!(!ticket.endpoint_addr().is_empty(), "No address available for the pairing code");
        let record = paxri_config::file::InvitationRecord {
            ticket: ticket.to_string(), nonce: random_id()?,
            expires_at_ms: unix_time_ms().saturating_add(PAIRING_CODE_LIFETIME.as_millis() as i64),
        };
        let record = tokio::task::spawn_blocking(move || {
            paxri_config::file::save_invitation(&path, &record)?;
            Ok::<_, anyhow::Error>(record)
        }).await??;
        let code = PairingCode::from_record(&record, &transport).context("Pairing invitation expired before publication")?;
        let mut g = gateway.lock().await;
        if refresh {
            for (_, mut p) in std::mem::take(&mut g.pairing.pending) {
                p.reply(&Decision::Rejected("The pairing code was refreshed".into()));
            }
            g.pairing.replies.clear();
            g.pairing.message = None;
        }
        g.pairing.code = Some(code);
        Ok(())
    }

    pub(super) async fn update_peer_ticket(
        gateway: &Mutex<Self>,
        ticket: EndpointTicket,
    ) -> Result<()> {
        let id = ticket.endpoint_addr().id.to_string();
        let text = ticket.to_string();
        Self::update_config(
            gateway,
            |g| {
                let Some((name, peer)) = g
                    .config
                    .peers
                    .iter()
                    .find(|(_, p)| p.endpoint_id.eq_ignore_ascii_case(&id))
                else {
                    return Ok(None);
                };
                if peer.ticket.as_ref() == Some(&text) {
                    return Ok(None);
                }
                let name = name.clone();
                let (updated, config) =
                    g.file
                        .prepare_peer(&name, &id, &text, None, PeerUpdate::Address)?;
                Ok(Some((updated, config, (name, ticket))))
            },
            |g, (name, ticket)| {
                g.transport.set_peer(name, ticket);
            },
        )
        .await?;
        Ok(())
    }

    fn contact(&self) -> Contact {
        self.transport.contact(crate::effective_device_name(&self.config))
    }

    async fn save_peer(
        gateway: &Mutex<Self>,
        peer: Contact,
        request_id: &str,
        incoming: bool,
    ) -> Result<String> {
        let id = peer.id().to_string();
        let display = Self::update_config(
            gateway,
            |g| {
                if incoming {
                    g.pairing.prune();
                    g.pairing.resolve_pending(&id, Some(request_id))?;
                }
                ensure!(id != g.transport.id(), "Cannot pair with this device");
                let (text, config, alias) = prepare_grant(&g.file, &g.config, &peer, request_id)?;
                Ok(Some((text, config, (alias, peer))))
            },
            |g, (alias, peer)| {
                g.transport.set_peer(alias.clone(), peer.ticket.clone());
                g.transport.remember_contact(&peer);
                let name = g.peer_device_name(&g.config.peers[&alias]).unwrap_or(alias);
                if incoming {
                    let contact = g.contact();
                    g.pairing.answer(&id, request_id, Decision::Accepted(contact));
                    g.pairing.message = Some(format!("Paired with {name}."));
                }
                name
            },
        )
        .await?
        .context("Failed to persist paired device")?;
        Ok(display)
    }

    pub(super) async fn answer_pairing(
        gateway: &Mutex<Self>,
        id: &str,
        request_id: Option<&str>,
        accept: bool,
    ) -> Result<()> {
        if !accept {
            let _io = super::lock_config_io(gateway).await;
            let mut g = gateway.lock().await;
            g.pairing.prune();
            let (resolved_id, pending) = g.pairing.resolve_pending(id, request_id)?;
            let (id, generation) = (resolved_id.to_owned(), pending.request_id.clone());
            let message = format!("Declined pairing with {}.", pending.peer.name);
            g.pairing.answer(&id, &generation, Decision::Rejected("Pairing request declined".into()));
            g.pairing.message = Some(message);
            return Ok(());
        }
        let (peer, generation) = {
            let mut g = gateway.lock().await;
            g.pairing.prune();
            let (_, pending) = g.pairing.resolve_pending(id, request_id)?;
            (pending.peer.clone(), pending.request_id.clone())
        };
        Self::save_peer(gateway, peer, &generation, true).await?;
        Ok(())
    }

    pub(super) fn join_pairing(&mut self, code: &str, gateway: &Arc<Mutex<Self>>) -> Result<PairingResult> {
        ensure!(
            self.pairing.outgoing.is_none(),
            "Already waiting for a pairing request"
        );
        let invite = Invitation::parse(code)?;
        let id = invite.ticket.endpoint_addr().id.to_string();
        check_join(&self.config, &self.transport.id(), &id)?;
        let local = self.contact();
        let transport = self.transport.clone();
        let gateway = gateway.clone();
        let request_id = random_id()?;
        let (cancel, canceled) = oneshot::channel();
        let (done, result) = watch::channel(None);
        let result = PairingResult(result);
        self.pairing.outgoing = Some(Outgoing {
            id: id.clone(),
            cancel: Some(cancel),
            result: result.clone(),
        });
        self.pairing.message = None;
        tokio::spawn(async move {
            let saved = transport.join_pairing(
                &invite, &local, &request_id, canceled,
                |peer| Self::save_peer(&gateway, peer, &request_id, false),
                |notice| super::unpair::queue_withdrawal(&gateway, &id, notice),
            ).await;
            let mut g = gateway.lock().await;
            g.pairing.outgoing = None;
            g.pairing.message = Some(match &saved {
                Ok(Some(name)) => format!("Paired with {name}."),
                Ok(None) => "Pairing request canceled.".into(),
                Err(e) => format!("Pairing failed: {e:#}"),
            });
            done.send_replace(Some(saved.map_err(|e| format!("{e:#}"))));
        });
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paxri_config::{DeviceCapabilities, DevicePlatform};

    fn pending(name: &str, request_id: &str) -> Result<(String, Pending)> {
        let dir = tempfile::tempdir()?;
        let key = paxri_native::identity::init(&dir.path().join("device.key"))?;
        let id = key.public().to_string();
        let (tx, _rx) = oneshot::channel();
        Ok((
            id,
            Pending {
                request_id: request_id.into(),
                expires_at: Instant::now() + APPROVAL_TIMEOUT,
                peer: Contact {
                    name: name.into(),
                    ticket: EndpointTicket::new(key.public().into()),
                    platform: DevicePlatform::Android,
                    capabilities: DeviceCapabilities::default(),
                },
                replies: vec![tx],
            },
        ))
    }

    fn submit(pairings: &mut Pairings, peer: &Contact, request_id: &str, token: &str) -> oneshot::Receiver<Decision> {
        let (reply, response) = oneshot::channel();
        pairings.receive(JoinRequest {
            request_id: request_id.into(),
            token: token.into(),
            peer: peer.clone(),
            expires_at: Instant::now() + APPROVAL_TIMEOUT,
            reply,
        });
        response
    }

    #[tokio::test(start_paused = true)]
    async fn expired_code_rejects_new_requests_and_preserves_authenticated_retries() -> Result<()> {
        let (id, phone) = pending("Phone", "first")?;
        let (_, other) = pending("Laptop", "first")?;
        let mut pairings = Pairings { code: Some(PairingCode::new(phone.peer.ticket.clone(), "old".into())), ..Default::default() };
        let first = submit(&mut pairings, &phone.peer, "first", "old");
        tokio::time::advance(PAIRING_CODE_LIFETIME).await;
        assert!(matches!(submit(&mut pairings, &other.peer, "first", "old").try_recv()?, Decision::Rejected(_)));

        drop(first);
        pairings.prune();
        assert!(pairings.resolve_pending(&id, Some("first")).is_err());
        pairings.code = Some(PairingCode::new(phone.peer.ticket.clone(), "new".into()));
        let mut retry = submit(&mut pairings, &phone.peer, "first", "old");
        assert!(pairings.resolve_pending(&id, Some("first")).is_ok());
        pairings.answer(&id, "first", Decision::Accepted(phone.peer.clone()));
        assert!(matches!(retry.try_recv()?, Decision::Accepted(_)));
        assert!(matches!(submit(&mut pairings, &phone.peer, "first", "old").try_recv()?, Decision::Accepted(_)));
        assert!(matches!(submit(&mut pairings, &phone.peer, "different", "old").try_recv()?, Decision::Rejected(_)));
        let _new = submit(&mut pairings, &other.peer, "fresh", "new");
        assert!(pairings.resolve_pending(&other.peer.id().to_string(), Some("fresh")).is_ok());
        Ok(())
    }

    #[test]
    fn resolve_pending_accepts_full_and_unique_short_ids() -> Result<()> {
        let mut pairings = Pairings::default();
        let (first_id, first) = pending("Phone", "req1")?;
        let (second_id, second) = pending("Laptop", "req2")?;
        pairings.pending.insert(first_id.clone(), first);
        pairings.pending.insert(second_id.clone(), second);

        assert_eq!(
            pairings.resolve_pending(&first_id[..4], None)?.0,
            first_id
        );
        assert_eq!(
            pairings
                .resolve_pending(&second_id[..8].to_uppercase(), Some("req2"))?
                .0,
            second_id
        );
        assert_eq!(
            pairings.resolve_pending(&first_id, Some("req1"))?.0,
            first_id
        );
        assert!(pairings.resolve_pending(&first_id[..8], Some("stale")).is_err());
        assert!(pairings.resolve_pending(&first_id[..3], None).is_err());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn late_retry_recovers_decision_for_the_full_approval_window() -> Result<()> {
        let (id, pending) = pending("Phone", "request")?;
        let token = String::from("code");
        let mut pairings = Pairings { code: Some(PairingCode::new(pending.peer.ticket.clone(), token.clone())), ..Default::default() };
        pairings.answer(&id, "request", Decision::Rejected("declined".into()));
        tokio::time::advance(APPROVAL_TIMEOUT - std::time::Duration::from_secs(1)).await;
        let (reply, response) = oneshot::channel();
        pairings.receive(JoinRequest {
            request_id: "request".into(), token, peer: pending.peer, reply,
            expires_at: Instant::now() + APPROVAL_TIMEOUT,
        });
        assert!(pairings.pending.is_empty());
        assert!(matches!(response.await?, Decision::Rejected(reason) if reason == "declined"));
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        pairings.prune();
        assert!(pairings.replies.is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn silent_request_and_its_duplicate_expire_at_the_first_deadline() -> Result<()> {
        let (id, pending) = pending("Phone", "request")?;
        let mut pairings = Pairings { code: Some(PairingCode::new(pending.peer.ticket.clone(), "code".into())), ..Default::default() };
        let first = submit(&mut pairings, &pending.peer, "request", "code");
        let second = std::time::Duration::from_secs(1);
        tokio::time::advance(APPROVAL_TIMEOUT - second).await;
        let duplicate = submit(&mut pairings, &pending.peer, "request", "code");
        assert!(pairings.resolve_pending(&id, Some("request")).is_ok());
        tokio::time::advance(second).await;
        let late = submit(&mut pairings, &pending.peer, "request", "code");
        assert!(pairings.resolve_pending(&id, Some("request")).is_err());
        for mut response in [first, duplicate, late] {
            assert_eq!(response.try_recv().unwrap_err(), oneshot::error::TryRecvError::Closed);
        }
        pairings.code = Some(PairingCode::new(pending.peer.ticket.clone(), "new".into()));
        let _fresh = submit(&mut pairings, &pending.peer, "fresh", "new");
        assert!(pairings.resolve_pending(&id, Some("fresh")).is_ok());
        Ok(())
    }

    #[test]
    fn withdrawal_only_dismisses_the_matching_request() -> Result<()> {
        let mut pairings = Pairings::default();
        let (id, newer) = pending("Phone", "new")?;
        pairings.pending.insert(id.clone(), newer);
        pairings.replies.insert((id.clone(), "old".into()), (
            Instant::now() + APPROVAL_TIMEOUT, Some(Decision::Rejected("declined".into())),
        ));
        pairings.withdraw(&id, Some("old"));
        assert!(pairings.replies.is_empty());
        assert!(pairings.resolve_pending(&id, Some("new")).is_ok());
        pairings.withdraw(&id, None);
        assert!(pairings.resolve_pending(&id, Some("new")).is_ok());
        pairings.withdraw(&id, Some("new"));
        assert!(pairings.pending.is_empty());
        Ok(())
    }

    #[test]
    fn receive_caps_pending_pairing_requests() -> Result<()> {
        let mut pairings = Pairings {
            code: Some(PairingCode::new(pending("Issuer", "local")?.1.peer.ticket, "0".repeat(32))),
            ..Default::default()
        };
        let mut receivers = Vec::new();
        for i in 0..paxri_config::limits::DEFAULT_MAX_PENDING_PAIRINGS {
            let dir = tempfile::tempdir()?;
            let key = paxri_native::identity::init(&dir.path().join("device.key"))?;
            let (reply, rx) = oneshot::channel();
            receivers.push(rx);
            pairings.receive(JoinRequest {
                token: "0".repeat(32),
                request_id: format!("req-{i}"),
                expires_at: Instant::now() + APPROVAL_TIMEOUT,
                peer: Contact {
                    name: format!("Dev-{i}"),
                    ticket: EndpointTicket::new(key.public().into()),
                    platform: DevicePlatform::Linux,
                    capabilities: DeviceCapabilities::default(),
                },
                reply,
            });
        }
        assert_eq!(
            pairings.pending.len(),
            paxri_config::limits::DEFAULT_MAX_PENDING_PAIRINGS
        );
        let dir = tempfile::tempdir()?;
        let key = paxri_native::identity::init(&dir.path().join("device.key"))?;
        let (reply, mut rx) = oneshot::channel();
        pairings.receive(JoinRequest {
            token: "0".repeat(32),
            request_id: "overflow".into(),
            expires_at: Instant::now() + APPROVAL_TIMEOUT,
            peer: Contact {
                name: "Extra".into(),
                ticket: EndpointTicket::new(key.public().into()),
                platform: DevicePlatform::Linux,
                capabilities: DeviceCapabilities::default(),
            },
            reply,
        });
        assert!(matches!(rx.try_recv(), Ok(Decision::Rejected(_))));
        assert_eq!(
            pairings.pending.len(),
            paxri_config::limits::DEFAULT_MAX_PENDING_PAIRINGS
        );
        Ok(())
    }
}
