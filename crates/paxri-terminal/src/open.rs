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
    size: Option<Size>,
    invocation: Invocation,
) -> Result<S::Stream> {
    let kind = if size.is_some() { StreamKind::Command } else { StreamKind::Pipe };
    timeout(Duration::from_secs(20), async {
        let mut stream = session.open(kind).await?;
        if let Some(size) = size {
            size.write(&mut stream).await?;
        }
        invocation.write(&mut stream).await?;
        match stream.read_u8().await? {
            wire::READY => Ok(stream),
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
    })
    .await
    .context("opening native terminal timed out")?
    .with_context(|| {
        if kind == StreamKind::Pipe {
            "Opening piped command (the remote gateway must support --pipe)"
        } else {
            "Opening native terminal"
        }
    })
}
