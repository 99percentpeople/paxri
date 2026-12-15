//! Logical request streams over a single owner-managed duplex connection.
use anyhow::{Context, Result};
use paxri_control::{ControlIo, ControlStream, StreamAcceptor, StreamConnector};
use std::{fmt, future::poll_fn, task::Poll};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

type Open = oneshot::Sender<Result<ControlStream>>;
struct PipeClient(mpsc::Sender<Open>);

impl fmt::Display for PipeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if cfg!(windows) {
            "private named pipe"
        } else {
            "private FIFO"
        })
    }
}

#[async_trait::async_trait]
impl StreamConnector for PipeClient {
    async fn open_stream(&self) -> Result<ControlStream> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(reply)
            .await
            .context("private gateway disconnected")?;
        result.await.context("private gateway disconnected")?
    }
}

struct PipeStreams(mpsc::Receiver<ControlStream>);

#[async_trait::async_trait]
impl StreamAcceptor for PipeStreams {
    async fn accept_stream(&mut self) -> Result<Option<ControlStream>> {
        Ok(self.0.recv().await)
    }
}

/// The owner closes the session independently of any endpoint clones held by
/// terminal views. Dropping its sender also closes the child's input pipe.
pub fn pipe_client(io: impl ControlIo + 'static) -> (impl StreamConnector, oneshot::Sender<()>) {
    let (open, mut requests) =
        mpsc::channel::<Open>(paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS);
    let (stop, stopped) = oneshot::channel();
    let mut session = yamux::Connection::new(io.compat(), Default::default(), yamux::Mode::Client);
    tokio::spawn(async move {
        let mut pending = None;
        let drive = poll_fn(|cx| {
            loop {
                // This also flushes writes and advances flow control for open streams.
                if session.poll_next_inbound(cx).is_ready() {
                    return Poll::Ready(());
                }
                let reply = match pending.take() {
                    Some(reply) => reply,
                    None => match requests.poll_recv(cx) {
                        Poll::Ready(Some(reply)) => reply,
                        Poll::Ready(None) => return Poll::Ready(()),
                        Poll::Pending => return Poll::Pending,
                    },
                };
                match session.poll_new_outbound(cx) {
                    Poll::Ready(stream) => {
                        let _ = reply.send(
                            stream
                                .map(|s| Box::new(s.compat()) as ControlStream)
                                .map_err(Into::into),
                        );
                    }
                    Poll::Pending => {
                        pending = Some(reply);
                        return Poll::Pending;
                    }
                }
            }
        });
        tokio::select! { _ = stopped => {}, _ = drive => {} }
        let _ = poll_fn(|cx| session.poll_close(cx)).await;
    });
    (PipeClient(open), stop)
}

pub fn pipe_server(io: impl ControlIo + 'static) -> impl StreamAcceptor {
    let (incoming, streams) =
        mpsc::channel::<ControlStream>(paxri_config::limits::DEFAULT_MAX_MANAGEMENT_CONNECTIONS);
    tokio::spawn(async move {
        let mut session =
            yamux::Connection::new(io.compat(), Default::default(), yamux::Mode::Server);
        loop {
            let next = tokio::select! {
                _ = incoming.closed() => break,
                next = poll_fn(|cx| session.poll_next_inbound(cx)) => next,
            };
            let Some(Ok(stream)) = next else { break };
            // A saturated management queue must not stall existing streams.
            if let Err(mpsc::error::TrySendError::Closed(_)) =
                incoming.try_send(Box::new(stream.compat()))
            {
                break;
            }
        }
    });
    PipeStreams(streams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn private_session_interleaves_streams_and_closes_with_its_owner() -> Result<()> {
        let (parent, child) = tokio::io::duplex(1024);
        let mut incoming = pipe_server(child);
        let (connector, owner) = pipe_client(parent);
        let endpoint = paxri_control::Endpoint::new(connector);
        let other_view = endpoint.clone();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut terminal = endpoint.open_stream().await?;
            terminal.write_u8(42).await?;
            let mut host_terminal = incoming
                .accept_stream()
                .await?
                .context("missing terminal")?;
            assert_eq!(host_terminal.read_u8().await?, 42);

            let mut query = other_view.open_stream().await?;
            query.write_u8(1).await?;
            let mut host_query = incoming.accept_stream().await?.context("missing query")?;
            assert_eq!(host_query.read_u8().await?, 1);
            host_query.write_u8(2).await?;
            assert_eq!(query.read_u8().await?, 2);
            drop(host_query);
            drop(query);

            host_terminal.write_u8(43).await?;
            assert_eq!(terminal.read_u8().await?, 43);
            drop(owner);
            assert!(incoming.accept_stream().await?.is_none());
            assert!(other_view.open_stream().await.is_err());
            Ok(())
        })
        .await?
    }
}
