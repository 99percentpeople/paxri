use async_channel::{Receiver, Sender, TrySendError};
use paxri_control::terminal::{
    self as wire,
    pty::{self, PtySize},
};
use tokio::{runtime::Handle, task::JoinHandle};

pub use pty::Output;
use paxri_pages::sessions::lifecycle::StreamEnd;
use wire::managed::{ForwardingFeatures, Key, Request};

pub enum SessionEvent {
    HostConfirmed,
    Connected,
    Output(Output),
    Ended(StreamEnd),
}

pub struct Session {
    io: pty::Session,
    size: Option<PtySize>,
    pub input: Input,
    task: JoinHandle<()>,
    end: Option<tokio::sync::oneshot::Sender<()>>,
}

// The UI cannot block on a full channel. A queued write waits for its predecessor
// so a mouse release, key or terminal reply cannot overtake an earlier write.
pub struct Input {
    sender: Sender<Vec<u8>>,
    runtime: Handle,
    pending: Option<Receiver<()>>,
}

impl Input {
    pub fn send(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let previous = self.pending.take().filter(|done| !done.is_closed());
        let bytes = if previous.is_none() {
            match self.sender.try_send(bytes) {
                Ok(()) | Err(TrySendError::Closed(_)) => return,
                Err(TrySendError::Full(bytes)) => bytes,
            }
        } else {
            bytes
        };
        let sender = self.sender.clone();
        let (done, pending) = async_channel::bounded(1);
        self.pending = Some(pending);
        self.runtime.spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.recv().await;
            }
            let _ = sender.send(bytes).await;
            drop(done);
        });
    }

    pub fn pending(&self) -> Option<Receiver<()>> {
        self.pending
            .as_ref()
            .filter(|done| !done.is_closed())
            .cloned()
    }
}

impl Session {
    pub fn start(
        peer: &str,
        key: Key,
        attach: bool,
        forwarding: ForwardingFeatures,
        ipc: Option<&paxri_control::Endpoint>,
        runtime: &Handle,
    ) -> (Self, Receiver<SessionEvent>) {
        let (io, keys, sizes) = pty::Session::channels();
        let (output, events) = async_channel::bounded(32);
        let address = ipc
            .cloned().unwrap_or_else(paxri_ipc::default_endpoint);
        let peer = peer.to_owned();
        let (end, mut stop) = tokio::sync::oneshot::channel();
        let task = runtime.spawn(async move {
            let result = async {
                // The first layout supplies the content area after tabs and padding.
                let size = tokio::select! {
                    biased;
                    _ = &mut stop => {
                        if attach {
                            let _ = paxri_control::managed_terminal(&address, peer, Request::End(key)).await;
                        }
                        return Ok(0);
                    }
                    size = sizes.recv() => size?,
                };
                let request = if attach {
                    Request::Attach(key, size.into())
                } else {
                    Request::Create(key, size.into())
                };
                let open = async {
                    let forwarding = if attach && forwarding.enabled() {
                        let original = paxri_control::terminal_forwarding_features(&address, peer.clone(), key).await?;
                        forwarding.intersection(original)
                    } else {
                        forwarding
                    };
                    if forwarding.enabled() {
                        let (stream, lease) = paxri_client::terminal_forwarding::connect(
                            &address, peer.clone(), key, size.into(), attach, forwarding.agent, forwarding.x11,
                        ).await?;
                        Ok((stream, Some(lease)))
                    } else {
                        let (stream, _) = paxri_control::managed_terminal(&address, peer.clone(), request).await?;
                        anyhow::Ok((stream, None))
                    }
                };
                let (mut stream, _forwarding) = tokio::select! {
                    biased;
                    _ = &mut stop => {
                        if attach {
                            let _ = paxri_control::managed_terminal(&address, peer, Request::End(key)).await;
                        }
                        return Ok(0);
                    }
                    res = open => res?,
                };
                let _ = output.send(SessionEvent::HostConfirmed).await;
                let history = tokio::select! {
                    biased;
                    _ = &mut stop => {
                        let _ = paxri_control::managed_terminal(&address, peer, Request::End(key)).await;
                        return Ok(0);
                    }
                    res = wire::managed::read_history(&mut stream) => res?,
                };
                if !history.is_empty() {
                    output
                        .send(SessionEvent::Output(Output::Replay(history)))
                        .await?;
                }
                let _ = output.send(SessionEvent::Connected).await;
                let (pty_tx, pty_rx) = async_channel::bounded(32);
                let forward = {
                    let output = output.clone();
                    async move {
                        while let Ok(item) = pty_rx.recv().await {
                            if output.send(SessionEvent::Output(item)).await.is_err() {
                                break;
                            }
                        }
                    }
                };
                let run = async move {
                    let res = wire::managed::client(stream, keys, sizes, &pty_tx, stop).await;
                    drop(pty_tx);
                    res
                };
                let (res, ()) = tokio::join!(run, forward);
                res
            }
            .await;
            let end = match result {
                Ok(code) => StreamEnd::Exited(code),
                Err(ref e) if e.is::<wire::managed::Rejected>() => {
                    StreamEnd::Rejected(format!("{e:#}"))
                }
                Err(ref e) if e.is::<tokio::time::error::Elapsed>() => StreamEnd::TimedOut,
                Err(e) => StreamEnd::Disconnected(format!("{e:#}")),
            };
            let _ = output.send(SessionEvent::Ended(end)).await;
        });
        let input = Input {
            sender: io.input.clone(),
            runtime: runtime.clone(),
            pending: None,
        };
        (
            Self {
                io,
                size: None,
                input,
                task,
                end: Some(end),
            },
            events,
        )
    }

    pub fn end(&mut self) {
        if let Some(end) = self.end.take() {
            let _ = end.send(());
        }
    }

    pub fn resize(&mut self, size: PtySize) {
        if self.size != Some(size) {
            self.size = Some(size);
            self.io.resize(size);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn attach_preserves_host_rejection_and_retries_transport_failure() -> anyhow::Result<()> {
        use paxri_control::{receive, respond};
        let dir = tempfile::Builder::new().prefix("paxri-attach-").tempdir()?;
        #[cfg(unix)]
        let ipc = dir.path().join("ipc/gateway.sock");
        #[cfg(windows)]
        let ipc = std::path::PathBuf::from(dir.path().file_name().unwrap());
        let mut gateway = paxri_ipc::bind_shared(&ipc, paxri_config::startup::IpcTransport::Socket).await?;
        let key = Key::new(1)?;
        for (reason, rejected) in [("Attachment refused", true), ("Route interrupted", false)] {
            let (mut session, events) = Session::start(
                "pi", key, true, ForwardingFeatures::default(), Some(&paxri_ipc::shared_endpoint(&ipc)), &Handle::current(),
            );
            session.resize(PtySize::default());
            let mut stream = gateway.accept_stream().await?.expect("shared listener closed");
            assert!(matches!(receive(&mut stream).await?, paxri_control::Command::ManagedTerminal {
                action: Request::Attach(received, _), ..
            } if received == key));
            let error = if rejected {
                wire::managed::Rejected::from(reason.to_owned()).into()
            } else {
                anyhow::Error::msg(reason)
            };
            respond::<()>(&mut stream, Err(error)).await?;
            let SessionEvent::Ended(end) = events.recv().await? else { panic!("expected attach failure") };
            let mut state = paxri_pages::sessions::lifecycle::SessionState::Reconnecting;
            state.on_stream_end(end, true);
            if rejected {
                assert_eq!(state, paxri_pages::sessions::lifecycle::SessionState::Ended(reason.into()));
            } else {
                assert!(state.is_reconnecting());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn first_layout_sizes_the_shell_and_enter_is_forwarded_once() -> anyhow::Result<()> {
        use paxri_control::{Command, receive, respond};
        use std::time::Duration;
        use tokio::time::timeout;

        let dir = tempfile::Builder::new()
            .prefix("p2p-gui-terminal-")
            .tempdir()?;
        #[cfg(unix)]
        let ipc = dir.path().join("ipc/gateway.sock");
        #[cfg(windows)]
        let ipc = std::path::PathBuf::from(dir.path().file_name().unwrap());
        let mut gateway = paxri_ipc::bind_shared(&ipc, paxri_config::startup::IpcTransport::Socket).await?;
        let (mut session, _output) =
            Session::start("pi", Key::new(1)?, false, ForwardingFeatures::default(), Some(&paxri_ipc::shared_endpoint(&ipc)), &Handle::current());
        let quiet = Duration::from_millis(50);
        assert!(timeout(quiet, gateway.accept_stream()).await.is_err());

        timeout(Duration::from_secs(5), async {
            let initial = PtySize {
                rows: 33,
                cols: 108,
                ..PtySize::default()
            };
            session.resize(initial);
            let mut stream = gateway.accept_stream().await?.expect("shared listener closed");
            let command = receive(&mut stream).await?;
            assert!(matches!(command, Command::ManagedTerminal { peer, action: Request::Create(_, size) }
                if peer == "pi" && size == initial.into()));
            respond(&mut stream, Ok(Vec::<Key>::new())).await?;
            tokio::io::AsyncWriteExt::write_u32(&mut stream, 0).await?;

            session.resize(initial);
            assert!(
                timeout(quiet, wire::Frame::read(&mut stream))
                    .await
                    .is_err()
            );
            session.input.send(vec![b'\r']);
            let input = wire::Frame::read(&mut stream).await?;
            assert!(matches!(input, wire::Frame::Data(bytes) if bytes == b"\r"));
            let resized = PtySize {
                cols: 80,
                ..initial
            };
            session.resize(resized);
            let resize = wire::Frame::read(&mut stream).await?;
            assert!(matches!(resize, wire::Frame::Resize(size) if size == resized.into()));
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn backpressure_preserves_input_and_query_reply_order() {
        let (sender, receiver) = async_channel::bounded(1);
        let mut input = Input {
            sender,
            runtime: Handle::current(),
            pending: None,
        };
        let expected = [
            b"key".as_slice(),
            b"\x1b[<0;4;8M",
            b"\x1b[5;8R",
            b"\x1b[<0;4;8m",
        ];
        for bytes in expected {
            input.send(bytes.to_vec());
        }
        let drained = input.pending().unwrap();
        for bytes in expected {
            assert_eq!(receiver.recv().await.unwrap(), bytes);
        }
        assert!(drained.recv().await.is_err());
        assert!(input.pending().is_none());
    }
}
