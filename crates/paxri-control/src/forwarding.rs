//! Only forwarding operations are accepted on a peer management stream.
use super::{Direction, ForwardProtocol, ForwardStatus, encode_frame, read, write, write_frame};
use anyhow::{Context, Result};
use paxri_config::{ListenPorts, TargetPorts};
use paxri_core::{PeerSession, StreamKind, request::{self, QueryTransport}};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

pub type Rules = BTreeMap<String, ForwardStatus>;

pub fn omit_dual_rules(rules: &mut Rules) {
    rules.retain(|_, rule| rule.protocol != ForwardProtocol::Both);
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ForwardDirectory {
    pub rules: BTreeMap<String, Rules>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PeerForward {
    List,
    Create {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paused: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<ForwardProtocol>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        listen: ListenPorts,
        target: TargetPorts,
        direction: Direction,
    },
    Edit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<ForwardProtocol>,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        listen: ListenPorts,
        target: TargetPorts,
        direction: Direction,
    },
    SetEnabled {
        id: String,
        enabled: bool,
    },
    Remove {
        id: String,
    },
}

impl PeerForward {
    pub fn requests_multiple_ports(&self) -> bool {
        matches!(self, Self::Create { listen, .. } | Self::Edit { listen, .. } if listen.is_group())
    }

    pub fn requested_protocol(&self) -> Option<ForwardProtocol> {
        match self {
            Self::Create { protocol, .. } | Self::Edit { protocol, .. } => *protocol,
            _ => None,
        }
    }
}

pub async fn receive(stream: &mut (impl AsyncRead + Unpin)) -> Result<PeerForward> {
    tokio::time::timeout(Duration::from_secs(5), read(stream)).await?
}

pub async fn reply(stream: &mut (impl AsyncWrite + Unpin), result: Result<Rules>) -> Result<()> {
    let result = result.map_err(|error| format!("{error:#}"));
    tokio::time::timeout(Duration::from_secs(5), write(stream, &result)).await?
}

pub async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    op: &PeerForward,
) -> Result<Rules> {
    write(stream, op).await?;
    let result: Result<Rules, String> = read(stream).await?;
    result.map_err(anyhow::Error::msg)
}

/// Query the peer over its authenticated session and express returned routes from the caller's side.
pub async fn query<T: QueryTransport>(
    transport: &T, owner: &str, session: T::Session, op: PeerForward,
) -> Result<Rules> {
    let mut rules = if matches!(op, PeerForward::List) {
        request::read_only(transport, &session.peer_id(), StreamKind::ForwardRules, |mut stream| async move {
            exchange(&mut stream, &PeerForward::List).await
        }).await
    } else {
        change_once(session, &op).await
    }.with_context(|| format!("Could not manage forwards on {owner}"))?;
    for rule in rules.values_mut() {
        rule.direction = rule.direction.opposite();
        rule.peer = owner.to_owned();
    }
    Ok(rules)
}

async fn change_once(session: impl PeerSession, op: &PeerForward) -> Result<Rules> {
    use tokio::time::{Instant, timeout_at};

    let deadline = Instant::now() + Duration::from_secs(8);
    let frame = encode_frame(op)?;
    let mut stream = timeout_at(deadline, session.open(StreamKind::ForwardRules))
        .await.context("Peer forwarding request timed out before sending")??;
    let reply: Result<Rules, String> = timeout_at(deadline, async {
        write_frame(&mut stream, &frame).await?;
        read(&mut stream).await
    }).await.context("Peer forwarding request timed out").and_then(|r| r)
        .context("Remote forwarding outcome unknown. Refresh the rules before retrying")?;
    reply.map_err(anyhow::Error::msg)
}
