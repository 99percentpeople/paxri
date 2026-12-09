//! Length-prefixed JSON control frames for `paxri/bulk/1` and primary-stream delegation (`0xf2`).
use super::monitor::TriggerDirection;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_FRAME: usize = 4096;

pub(super) async fn write_frame<T: Serialize>(
    tx: &mut iroh::endpoint::SendStream,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_FRAME,
        "oversized auxiliary control frame"
    );
    tx.write_u16(bytes.len() as u16).await?;
    tx.write_all(&bytes).await?;
    Ok(())
}

pub(super) async fn read_frame<T: DeserializeOwned>(
    rx: &mut iroh::endpoint::RecvStream,
) -> Result<T> {
    let len = rx.read_u16().await? as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&len),
        "invalid auxiliary control frame size"
    );
    let mut buf = vec![0u8; len];
    rx.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DelegateReject {
    Disabled,
    NoSecondaryInterface,
    Busy,
    CoolingDown,
    AlreadyActive,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct DelegateRequest {
    /// Bottleneck direction from the receiver's (delegated initiator's) point of view.
    pub(super) peer_direction: TriggerDirection,
    pub(super) observed_bps: u64,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct DelegateReply {
    pub(crate) accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<DelegateReject>,
}

impl DelegateReply {
    pub(super) fn accept() -> Self {
        Self {
            accepted: true,
            reason: None,
        }
    }

    pub(super) fn reject(reason: DelegateReject) -> Self {
        Self {
            accepted: false,
            reason: Some(reason),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ClientHello {
    pub(super) token: [u8; 16],
    pub(super) local_alt_interfaces: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ServerHello {
    pub(super) accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<String>,
    pub(super) responder_alt_interfaces: u8,
    pub(super) turn_available: bool,
    pub(super) relay_urls: Vec<paxri_config::Url>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum PathProposal {
    Direct {
        path_id: u32,
    },
    AuxTurnOffer {
        candidate: crate::gateway::turn::Candidate,
    },
    AuxTurnSelect {
        path_id: u32,
    },
    AuxRelayOffer {
        candidate: crate::gateway::aux_relay::RelayCandidate,
    },
    AuxRelaySelect {
        path_id: u32,
    },
    Abort {
        reason: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum PathResponse {
    Ready,
    AuxTurnAnswer {
        candidate: crate::gateway::turn::Candidate,
    },
    AuxRelayAnswer {
        candidate: crate::gateway::aux_relay::RelayCandidate,
    },
    Rejected {
        reason: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum CommitDecision {
    Commit,
    Reject { reason: String },
}

/// After `CommitDecision::Commit` and its `1` acknowledgement, the same bidirectional
/// control stream stays open for load reports. Each subsequent byte is one complete
/// report: bits 0..3 are primary TX, primary RX, auxiliary TX, and auxiliary RX
/// pressure respectively. Bits 4..7 are reserved and must be zero.
///
/// Reports describe only this endpoint's own passive observations. Never transmit
/// pressure inferred from a peer report, which would echo that state back to its
/// source. No payload sample or throughput measurement is sent on this channel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LoadReport {
    pub(super) primary_tx: bool,
    pub(super) primary_rx: bool,
    pub(super) auxiliary_tx: bool,
    pub(super) auxiliary_rx: bool,
}

impl LoadReport {
    pub(super) fn encode(self) -> u8 {
        u8::from(self.primary_tx)
            | (u8::from(self.primary_rx) << 1)
            | (u8::from(self.auxiliary_tx) << 2)
            | (u8::from(self.auxiliary_rx) << 3)
    }

    pub(super) fn decode(flags: u8) -> Result<Self> {
        ensure!(flags & 0xf0 == 0, "invalid auxiliary load-report flags");
        Ok(Self {
            primary_tx: flags & 1 != 0,
            primary_rx: flags & 2 != 0,
            auxiliary_tx: flags & 4 != 0,
            auxiliary_rx: flags & 8 != 0,
        })
    }
}
