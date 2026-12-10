//! The authenticated, multiplexed connection exposed by a P2P backend.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::future::Future;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL: &[u8] = b"paxri/session/1";

/// Local QUIC transmit priorities, ordered from bulk data to control traffic.
pub mod priority {
    pub const BULK: i32 = -1;
    pub const NORMAL: i32 = 0;
    pub const INTERACTIVE: i32 = 1;
    pub const CONTROL: i32 = 2;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum StreamKind {
    Services = 1,
    Terminal = 2,
    Command = 3,
    Listen = 4,
    ForwardedTcp = 5,
    Files = 6,
    ForwardRules = 7,
    Pipe = 8,
    ManagedTerminal = 9,
    ForwardedUdp = 10,
}

impl StreamKind {
    pub async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        Self::from_tag(stream.read_u8().await?)
    }

    pub fn from_tag(tag: u8) -> Result<Self> {
        Ok(match tag {
            1 => Self::Services,
            2 => Self::Terminal,
            3 => Self::Command,
            4 => Self::Listen,
            5 => Self::ForwardedTcp,
            6 => Self::Files,
            7 => Self::ForwardRules,
            8 => Self::Pipe,
            9 => Self::ManagedTerminal,
            10 => Self::ForwardedUdp,
            n => bail!("Unknown peer stream type {n}"),
        })
    }

    pub async fn write(self, stream: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        stream.write_u8(self as u8).await?;
        stream.flush().await?;
        Ok(())
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Services => "Peer services",
            Self::Terminal => "Terminal",
            Self::Command => "Command",
            Self::Listen => "Remote listener",
            Self::ForwardedTcp => "Forwarded TCP",
            Self::Files => "File transfer",
            Self::ForwardRules => "Forwarding rules",
            Self::Pipe => "Piped command",
            Self::ManagedTerminal => "Managed terminal",
            Self::ForwardedUdp => "Forwarded UDP",
        }
    }
}

/// Local scheduling information. Only the stream kind is written to the peer.
pub enum StreamRequest {
    Kind(StreamKind),
    /// High-priority liveness or device-info query using `StreamKind::Services` on the wire.
    ServiceProbe,
    /// File transfer stream carrying its local direction for asymmetric-path routing.
    File {
        direction: FileDirection,
    },
}

/// Optional local transmit scheduling hint for a session stream.
pub trait StreamPriority {
    fn set_priority(&self, _priority: i32) {}
}

impl StreamPriority for tokio::io::DuplexStream {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileDirection {
    Upload,
    Download,
}

impl From<StreamKind> for StreamRequest {
    fn from(kind: StreamKind) -> Self {
        Self::Kind(kind)
    }
}

impl StreamRequest {
    pub fn kind(self) -> StreamKind {
        match self {
            Self::Kind(kind) => kind,
            Self::ServiceProbe => StreamKind::Services,
            Self::File { .. } => StreamKind::Files,
        }
    }
}

pub trait PeerSession: Clone + Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + StreamPriority + Unpin + Send + 'static;
    fn peer_id(&self) -> String;
    fn open(
        &self,
        request: impl Into<StreamRequest> + Send,
    ) -> impl Future<Output = Result<Self::Stream>> + Send;
}

/// The backend delivers streams opened by the peer on both dialed and accepted sessions.
pub struct IncomingStream<S: PeerSession> {
    pub session: S,
    pub kind: StreamKind,
    pub stream: S::Stream,
}

pub trait Transport: Send + Sync + 'static {
    type Session: PeerSession;
    fn session(&self, peer: &str) -> impl Future<Output = Result<Self::Session>> + Send;

    fn open(
        &self,
        peer: &str,
        request: impl Into<StreamRequest> + Send,
    ) -> impl Future<Output = Result<<Self::Session as PeerSession>::Stream>> + Send {
        async move { self.session(peer).await?.open(request).await }
    }
}
