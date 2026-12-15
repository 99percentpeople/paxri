//! Open a terminal or command stream on an authenticated peer.
use crate::{self as wire, Size, exec::Invocation};
use anyhow::{Context, Result, bail};
use paxri_core::{PeerSession, StreamKind};
use std::time::Duration;
use tokio::{io::AsyncReadExt, time::timeout};

/// Create a gateway-managed interactive shell for the local CLI.
pub async fn open_shell<T: paxri_core::request::QueryTransport>(
    transport: &T,
    peer_id: &str,
    size: Size,
) -> Result<<T::Session as paxri_core::PeerSession>::Stream> {
    use wire::managed::{Key, Request, list, read_history, request};
    let keys = list(transport, peer_id).await?;
    let number = keys.iter().map(|key| key.number).max().unwrap_or(0).saturating_add(1);
    let session = transport.online_by_id(peer_id)?;
    let (mut stream, _) = request(session, Request::Create(Key::new(number)?, size)).await?;
    read_history(&mut stream).await?;
    Ok(stream)
}

pub async fn open<S: PeerSession>(
    session: S,
    size: Size,
    invocation: Invocation,
) -> Result<S::Stream> {
    timeout(Duration::from_secs(20), async {
        let mut stream = session.open(StreamKind::Command).await?;
        size.write(&mut stream).await?;
        invocation.write(&mut stream).await?;
        ready(&mut stream).await?;
        anyhow::Ok(stream)
    })
    .await
    .context("opening native terminal timed out")?
    .context("Opening native terminal")
}

/// Leave the launch reply on the stream so the CLI can send stdin immediately.
pub async fn start_pipe<S: PeerSession>(
    session: S,
    invocation: Invocation,
) -> Result<S::Stream> {
    timeout(Duration::from_secs(20), async {
        let mut stream = session.open(StreamKind::Pipe).await?;
        invocation.write(&mut stream).await?;
        anyhow::Ok(stream)
    })
    .await
    .context("opening piped command timed out")?
    .context("Opening piped command")
}

pub(crate) async fn ready(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> Result<()> {
    match stream.read_u8().await? {
        wire::READY => Ok(()),
        wire::DENIED => bail!(
            "The remote gateway denied the terminal request. Check pairing and command execution permissions."
        ),
        wire::BUSY => bail!("All native terminal sessions are in use"),
        wire::PRIVILEGED => {
            bail!("The remote gateway needs a regular user account for commands")
        }
        wire::UNAVAILABLE => {
            bail!("The remote gateway could not start the requested program")
        }
        _ => bail!("Invalid terminal handshake"),
    }
}
