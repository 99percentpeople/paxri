//! An invitation opens only the pairing protocol. A gateway operator decides whether to trust the caller.
use super::NativeTransport;
use crate::{CONNECT_TIMEOUT, EndpointTicket};
use anyhow::{Context, Result, bail, ensure};
use iroh::{
    EndpointId,
    endpoint::Connection,
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{Instant, sleep_until, timeout},
};

pub(super) const PROTOCOL: &[u8] = b"paxri/pair/1";
const MAX_FRAME: usize = 16 * 1024;
/// How long the initiator can retry the same pairing request and recover its decision.
pub const APPROVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Contact {
    pub name: String,
    pub ticket: EndpointTicket,
    pub platform: paxri_config::DevicePlatform,
    pub capabilities: paxri_config::DeviceCapabilities,
}

impl Contact {
    pub fn id(&self) -> EndpointId {
        self.ticket.endpoint_addr().id
    }

    fn validate(&self, remote: EndpointId) -> Result<()> {
        ensure!(
            self.id() == remote,
            "Pairing identity does not match the authenticated device"
        );
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 256
                && !self.name.chars().any(char::is_control),
            "Invalid device name"
        );
        Ok(())
    }
}

pub struct Invitation {
    pub ticket: EndpointTicket,
    pub token: String,
}

impl Invitation {
    pub fn encode(ticket: &str, token: &str) -> String {
        format!("paxri1.{ticket}.{token}")
    }

    pub fn parse(code: &str) -> Result<Self> {
        ensure!(code.len() <= MAX_FRAME, "Pairing code is too long");
        let (ticket, token) = code
            .trim()
            .strip_prefix("paxri1.")
            .and_then(|rest| rest.split_once('.'))
            .context("Invalid pairing code. Paste the entire code from the other device.")?;
        ensure!(
            token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid pairing code"
        );
        Ok(Self {
            ticket: ticket
                .parse()
                .context("Invalid device address in pairing code")?,
            token: token.into(),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Decision {
    Accepted(Contact),
    Rejected(String),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum PairRequest {
    Join {
        request_id: String,
        token: String,
        contact: Contact,
    },
    Unpair {
        pairing_id: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum UnpairAck {
    Cleared,
    NewerPairing,
}

/// Legacy aliases may lack a generation. All recorded generations must agree
/// with the notice, and a wholly legacy pairing accepts only a legacy notice.
pub fn matches_pairing_generation<'a>(
    expected: Option<&str>,
    aliases: impl IntoIterator<Item = Option<&'a str>>,
) -> bool {
    let mut recorded = aliases.into_iter().flatten();
    recorded.next() == expected && recorded.all(|id| Some(id) == expected)
}

pub enum Incoming {
    Join(JoinRequest),
    Unpair {
        authenticated_id: String,
        pairing_id: Option<String>,
        reply: oneshot::Sender<Result<UnpairAck, String>>,
    },
}

pub struct JoinRequest {
    pub request_id: String,
    pub token: String,
    pub peer: Contact,
    pub expires_at: Instant,
    pub reply: oneshot::Sender<Decision>,
}

#[derive(Debug)]
pub(super) struct PairingHandler {
    incoming: mpsc::Sender<Incoming>,
    slots: Semaphore,
    drain_on_shutdown: bool,
}

impl PairingHandler {
    pub(super) fn new(incoming: mpsc::Sender<Incoming>, drain_on_shutdown: bool) -> Self {
        Self {
            incoming,
            slots: Semaphore::new(16),
            drain_on_shutdown,
        }
    }

    async fn serve(&self, conn: Connection) -> Result<()> {
        let _permit = self.slots.try_acquire().context("Pairing is busy")?;
        let (mut tx, mut rx) = timeout(CONNECT_TIMEOUT, conn.accept_bi()).await??;
        let bytes = timeout(CONNECT_TIMEOUT, rx.read_to_end(MAX_FRAME)).await??;
        let bytes = match serde_json::from_slice::<PairRequest>(&bytes)? {
            PairRequest::Join {
                token,
                contact,
                request_id,
            } => {
                contact.validate(conn.remote_id())?;
                ensure!(
                    request_id.len() == 32 && request_id.bytes().all(|b| b.is_ascii_hexdigit()),
                    "Invalid pairing request ID"
                );
                let (reply, response) = oneshot::channel();
                let expires_at = Instant::now() + APPROVAL_TIMEOUT;
                self.incoming
                    .try_send(Incoming::Join(JoinRequest {
                        request_id,
                        token,
                        peer: contact,
                        expires_at,
                        reply,
                    }))
                    .map_err(|_| anyhow::anyhow!("Pairing is busy"))?;
                let decision = tokio::select! {
                    _ = conn.closed() => return Ok(()),
                    _ = tx.stopped() => return Ok(()),
                    _ = sleep_until(expires_at) => bail!("Pairing approval timed out"),
                    result = response => result.context("Pairing request closed")?,
                };
                serde_json::to_vec(&decision)?
            }
            PairRequest::Unpair { pairing_id } => {
                let (reply, response) = oneshot::channel();
                self.incoming
                    .try_send(Incoming::Unpair {
                        authenticated_id: conn.remote_id().to_string(),
                        pairing_id,
                        reply,
                    })
                    .map_err(|_| anyhow::anyhow!("Pairing is busy"))?;
                serde_json::to_vec(&response.await?)?
            }
        };
        ensure!(bytes.len() <= MAX_FRAME, "Pairing response too large");
        timeout(CONNECT_TIMEOUT, tx.write_all(&bytes)).await??;
        tx.finish()?;
        let _ = timeout(CONNECT_TIMEOUT, tx.stopped()).await;
        Ok(())
    }
}

impl ProtocolHandler for PairingHandler {
    async fn shutdown(&self) {
        // A one-shot issuer can exit immediately after the operator's answer.
        // Let active handlers finish their QUIC replies before the router closes them.
        if self.drain_on_shutdown {
            let _ = timeout(CONNECT_TIMEOUT, self.slots.acquire_many(16)).await;
        }
    }

    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        self.serve(conn)
            .await
            .map_err(|e| AcceptError::from_boxed(e.into()))
    }
}

async fn wait_for_decision<F: Future<Output = Result<Decision>>>(
    mut cancel: oneshot::Receiver<()>,
    mut request: impl FnMut() -> F,
) -> Result<Option<Decision>> {
    let exchange = async {
        match request().await {
            Ok(decision) => Ok(decision),
            Err(_) => request().await,
        }
    };
    let decision = tokio::select! {
        biased;
        _ = &mut cancel => Ok(None),
        result = timeout(APPROVAL_TIMEOUT, exchange) => {
            result.context("Pairing approval timed out").and_then(|decision| decision.map(Some))
        }
    };
    // A sender racing a reply either wins here or sees a closed channel.
    // Once this returns an approval, its settings write runs to completion.
    cancel.close();
    if cancel.try_recv().is_ok() { Ok(None) } else { decision }
}

impl NativeTransport {
    pub async fn notify_unpair(
        &self,
        id: &str,
        pending: &paxri_config::PendingUnpair,
    ) -> Result<UnpairAck> {
        let ticket: EndpointTicket = pending.ticket.parse()?;
        let dest = ticket.endpoint_addr();
        ensure!(
            dest.id.to_string().eq_ignore_ascii_case(id),
            "Unpair address does not match the device"
        );
        let request = PairRequest::Unpair {
            pairing_id: pending.pairing_id.clone(),
        };
        timeout(std::time::Duration::from_secs(8), async {
            let conn = super::addresses::dial(&self.endpoint, dest.clone(), PROTOCOL).await?;
            let (mut tx, mut rx) = conn.open_bi().await?;
            tx.write_all(&serde_json::to_vec(&request)?).await?;
            tx.finish()?;
            let answer: Result<UnpairAck, String> =
                serde_json::from_slice(&rx.read_to_end(MAX_FRAME).await?)?;
            answer.map_err(anyhow::Error::msg)
        })
        .await
        .context("Peer unpair confirmation timed out")?
    }

    /// Both clients use the same deadline and reuse the request ID on the one retry.
    /// Once a join may have reached the issuer, an ambiguous outcome needs a
    /// generation-bound withdrawal: the issuer saves its grant before replying.
    pub async fn join_pairing<T, S, W>(
        &self,
        invite: &Invitation,
        local: &Contact,
        request_id: &str,
        cancel: oneshot::Receiver<()>,
        save: impl FnOnce(Contact) -> S,
        queue_withdrawal: impl FnOnce(paxri_config::PendingUnpair) -> W,
    ) -> Result<Option<T>>
    where
        S: Future<Output = Result<T>>,
        W: Future<Output = Result<bool>>,
    {
        let submitted = AtomicBool::new(false);
        let decision = wait_for_decision(cancel, || {
            self.request_pairing(invite, local, request_id, &submitted)
        }).await;
        let outcome = match decision {
            Ok(Some(Decision::Rejected(reason))) => bail!("{reason}"),
            Ok(Some(Decision::Accepted(peer))) => match save(peer).await {
                Ok(saved) => return Ok(Some(saved)),
                Err(error) => Err(error),
            },
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        if submitted.into_inner() {
            let id = invite.ticket.endpoint_addr().id.to_string();
            let notice = paxri_config::PendingUnpair {
                name: format!("Device {}", paxri_config::peer_id::default_prefix(&id)),
                ticket: invite.ticket.to_string(),
                request_id: request_id.to_owned(),
                pairing_id: Some(request_id.to_owned()),
                expires_at_ms: super::unpair::new_deadline_ms(),
            };
            match queue_withdrawal(notice.clone()).await {
                Ok(true) => {}
                // Preserve any older notice. If storage failed, still try the live peer.
                queued => {
                    self.notify_unpair(&id, &notice).await.with_context(|| match queued {
                        Err(error) => format!("Withdrawing pairing after saving the notice failed: {error:#}"),
                        _ => "Withdrawing pairing request".to_owned(),
                    })?;
                }
            }
        }
        outcome
    }

    async fn request_pairing(
        &self,
        invite: &Invitation,
        local: &Contact,
        request_id: &str,
        submitted: &AtomicBool,
    ) -> Result<Decision> {
        let dest = invite.ticket.endpoint_addr();
        let bytes = serde_json::to_vec(&PairRequest::Join {
            request_id: request_id.into(),
            token: invite.token.clone(),
            contact: local.clone(),
        })?;
        ensure!(bytes.len() <= MAX_FRAME, "Pairing request too large");
        let (conn, mut rx) = timeout(CONNECT_TIMEOUT, async {
            let conn = super::addresses::dial(&self.endpoint, dest.clone(), PROTOCOL).await?;
            let (mut tx, rx) = conn.open_bi().await?;
            submitted.store(true, Ordering::Relaxed);
            tx.write_all(&bytes).await?;
            tx.finish()?;
            Ok::<_, anyhow::Error>((conn, rx))
        })
        .await
        .context("Could not reach the device for pairing")??;
        let decision: Decision = serde_json::from_slice(&rx.read_to_end(MAX_FRAME).await?)?;
        if let Decision::Accepted(peer) = &decision {
            peer.validate(conn.remote_id())?;
        }
        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paxri_config::{DeviceCapabilities, DevicePlatform};

    #[tokio::test(start_paused = true)]
    async fn retry_uses_the_remaining_approval_time() {
        let (_signal, cancel) = oneshot::channel();
        let start = tokio::time::Instant::now();
        let mut requests = 0;
        let result = wait_for_decision(cancel, || {
            requests += 1;
            let first = requests == 1;
            async move {
                if first {
                    tokio::time::sleep(std::time::Duration::from_secs(90)).await;
                    bail!("lost reply");
                }
                std::future::pending().await
            }
        }).await;
        assert_eq!(requests, 2);
        assert_eq!(start.elapsed(), APPROVAL_TIMEOUT);
        assert_eq!(result.unwrap_err().to_string(), "Pairing approval timed out");
    }

    #[tokio::test]
    async fn cancellation_during_reply_wins_before_the_local_commit() {
        let (signal, cancel) = oneshot::channel();
        let mut signal = Some(signal);
        let result = wait_for_decision(cancel, || {
            signal.take().unwrap().send(()).unwrap();
            let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
            std::future::ready(Ok(Decision::Accepted(Contact {
                name: "Desk".into(),
                ticket: EndpointTicket::new(iroh::EndpointAddr::new(id)),
                platform: DevicePlatform::Linux,
                capabilities: DeviceCapabilities::default(),
            })))
        }).await.unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn unpair_matches_recorded_generations_across_current_and_legacy_aliases() {
        assert!(matches_pairing_generation(None, [None]));
        assert!(matches_pairing_generation(Some("current"), [None, Some("current"), Some("current")]));
        assert!(!matches_pairing_generation(Some("old"), [None, Some("current")]));
        assert!(!matches_pairing_generation(Some("old"), [Some("old"), Some("current")]));
        assert!(!matches_pairing_generation(Some("current"), [None]));
        assert!(!matches_pairing_generation(None, [Some("current")]));
    }

    #[test]
    fn pairing_requests_carry_explicit_type_and_initiator_contact() -> Result<()> {
        let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
        let join = serde_json::to_value(PairRequest::Join {
            token: "invitation".into(),
            request_id: "attempt".into(),
            contact: Contact {
                name: "Phone".into(),
                ticket: EndpointTicket::new(iroh::EndpointAddr::new(id)),
                platform: DevicePlatform::Android,
                capabilities: DeviceCapabilities::default(),
            },
        })?;
        assert_eq!(join["type"], "join");
        assert_eq!(join["contact"]["name"], "Phone");
        assert_eq!(join["contact"]["platform"], "android");

        let unpair = serde_json::to_value(PairRequest::Unpair {
            pairing_id: Some("gen".into()),
        })?;
        assert_eq!(unpair["type"], "unpair");
        assert_eq!(unpair["pairing_id"], "gen");
        Ok(())
    }

    #[test]
    fn contacts_validate_identity_and_platforms() -> Result<()> {
        let id = iroh::SecretKey::from_bytes(&[3; 32]).public();
        let mut message = serde_json::json!({
            "name": "Desktop",
            "ticket": EndpointTicket::new(iroh::EndpointAddr::new(id)),
            "platform": "linux",
            "capabilities": DeviceCapabilities::default(),
        });
        for platform in [
            DevicePlatform::Android,
            DevicePlatform::Windows,
            DevicePlatform::Linux,
            DevicePlatform::MacOs,
            DevicePlatform::Web,
        ] {
            message["platform"] = platform.as_str().into();
            let contact: Contact = serde_json::from_value(message.clone())?;
            assert_eq!(contact.platform, platform);
            contact.validate(id)?;
            assert_eq!(
                serde_json::to_value(contact)?["platform"],
                platform.as_str()
            );
        }
        message["platform"] = "future-os".into();
        let contact: Contact = serde_json::from_value(message)?;
        assert_eq!(contact.platform, DevicePlatform::Unknown);
        assert!(
            contact
                .validate(iroh::SecretKey::from_bytes(&[4; 32]).public())
                .is_err()
        );
        Ok(())
    }
}
