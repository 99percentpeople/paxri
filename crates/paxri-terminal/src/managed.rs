//! Owner-scoped, gateway-hosted interactive terminals.
use crate::{Frame, Size};
use anyhow::{Context, Result, bail, ensure};
use paxri_core::{PeerSession, StreamKind, request::{self, QueryTransport}};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Notify,
    time::timeout,
};

pub const HISTORY_LIMIT: usize = 256 * 1024;
pub const SESSION_LIMIT: usize = paxri_core::limits::DEFAULT_MAX_TERMINAL_SESSIONS;
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const HISTORY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const KEEPALIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub number: usize,
    pub nonce: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ForwardingFeatures {
    pub agent: bool,
    pub x11: bool,
}

impl ForwardingFeatures {
    pub fn enabled(self) -> bool { self.agent || self.x11 }

    pub fn intersection(self, other: Self) -> Self {
        Self { agent: self.agent && other.agent, x11: self.x11 && other.x11 }
    }
}

/// Only per-attachment reverse route IDs and a substitute X11 cookie cross the peer connection.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Forwards {
    pub agent: Option<paxri_core::reverse::ListenerId>,
    pub x11: Option<X11Forward>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct X11Forward {
    pub listener: paxri_core::reverse::ListenerId,
    pub cookie: Cookie,
    pub screen: u16,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Cookie(pub [u8; 16]);

impl std::fmt::Debug for Cookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<X11 cookie>")
    }
}

impl Forwards {
    pub fn enabled(self) -> bool {
        self.agent.is_some() || self.x11.is_some()
    }
}

impl Key {
    pub fn new(number: usize) -> Result<Self> {
        Ok(Self {
            number,
            nonce: getrandom::u64().context("generating session identifier")?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellChoice {
    pub selector: String,
    pub label: String,
    pub selected: bool,
    pub available: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    List,
    ListShells,
    CreateShell(Key, Size, String, Forwards),
    Forwarding(Key),
    Create(Key, Size),
    Attach(Key, Size),
    CreateForwarded(Key, Size, Forwards),
    AttachForwarded(Key, Size, Forwards),
    End(Key),
}

impl Request {
    pub fn selects_shell(&self) -> bool {
        matches!(self, Self::ListShells | Self::CreateShell(..))
    }

    pub fn attaches(&self) -> bool {
        matches!(self, Self::Create(..) | Self::CreateShell(..) | Self::Attach(..)
            | Self::CreateForwarded(..) | Self::AttachForwarded(..))
    }
}

/// A definitive response from the gateway, as opposed to a lost stream or timeout.
#[derive(Debug)]
pub struct Rejected(String);

/// Missing-session reply also sent by older gateways.
pub const SESSION_ENDED: &str = "Session has ended";

impl From<String> for Rejected {
    fn from(reason: String) -> Self {
        Self(reason)
    }
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Rejected {}

pub async fn write<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), value: &T) -> Result<()> {
    write_limited(w, value, 4096).await
}

async fn write_limited<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), value: &T, limit: usize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= limit, "terminal management message too large");
    w.write_u16(data.len() as u16).await?;
    w.write_all(&data).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    read_limited(r, 4096).await
}

async fn read_limited<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<T> {
    let len = usize::from(r.read_u16().await?);
    ensure!(
        (1..=limit).contains(&len),
        "invalid terminal management message size"
    );
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

pub async fn request<S: PeerSession>(peer: S, action: Request) -> Result<(S::Stream, Vec<Key>)> {
    request_with_timeout(peer, action, DEFAULT_REQUEST_TIMEOUT).await
}

pub async fn request_with_timeout<S: PeerSession>(
    peer: S,
    action: Request,
    limit: Duration,
) -> Result<(S::Stream, Vec<Key>)> {
    timeout(limit, async {
        let stream = peer.open(StreamKind::ManagedTerminal).await?;
        exchange(stream, action).await
    })
    .await
    .context("terminal request timed out")?
}

/// Refresh the directory using the gateway’s shared query budget.
pub async fn list<T: QueryTransport>(transport: &T, peer_id: &str) -> Result<Vec<Key>> {
    request::read_only(transport, peer_id, StreamKind::ManagedTerminal, |stream| async {
        exchange(stream, Request::List).await.map(|(_, keys)| keys)
    }).await
}

// Only the shell inventory reply may use the full u16 frame. Requests stay capped at 4 KiB.
pub async fn write_shells(w: &mut (impl AsyncWrite + Unpin), choices: Result<Vec<ShellChoice>, String>) -> Result<()> {
    write_limited(w, &choices, u16::MAX as usize).await
}

pub async fn list_shells<T: QueryTransport>(transport: &T, peer_id: &str) -> Result<Vec<ShellChoice>> {
    request::read_only(transport, peer_id, StreamKind::ManagedTerminal, |mut stream| async move {
        write(&mut stream, &Request::ListShells).await?;
        let reply: Result<Vec<ShellChoice>, String> = read_limited(&mut stream, u16::MAX as usize).await?;
        Ok(reply.map_err(Rejected)?)
    }).await
}

pub async fn forwarding_features<T: QueryTransport>(transport: &T, peer_id: &str, key: Key) -> Result<ForwardingFeatures> {
    request::read_only(transport, peer_id, StreamKind::ManagedTerminal, |stream| async {
        exchange(stream, Request::Forwarding(key)).await.map(|(_, features)| features)
    }).await
}

pub async fn exchange<S: AsyncRead + AsyncWrite + Unpin, T: DeserializeOwned>(mut stream: S, action: Request) -> Result<(S, T)> {
    write(&mut stream, &action).await?;
    let reply: Result<T, String> = read(&mut stream)
        .await.context("the peer gateway must support managed terminals")?;
    let keys = reply.map_err(Rejected)?;
    Ok((stream, keys))
}

pub async fn read_history(input: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    read_history_with_timeout(input, HISTORY_IDLE_TIMEOUT).await
}

/// Read replay history while requiring forward progress within `idle_timeout` per chunk.
pub async fn read_history_with_timeout(
    input: &mut (impl AsyncRead + Unpin),
    idle_timeout: Duration,
) -> Result<Vec<u8>> {
    let length = timeout(idle_timeout, input.read_u32())
        .await
        .context("terminal history header timed out")?? as usize;
    ensure!(length <= HISTORY_LIMIT, "invalid terminal history length");
    let mut bytes = vec![0; length];
    let mut offset = 0;
    while offset < length {
        let read = timeout(idle_timeout, input.read(&mut bytes[offset..]))
            .await
            .context("terminal history timed out")??;
        ensure!(read > 0, "terminal history ended unexpectedly");
        offset += read;
    }
    Ok(bytes)
}

// Tag 4 is confined to managed streams. The gateway only sends it in response
// to an opted-in client, and never forwards it to the child process.
pub async fn read_frame(input: &mut (impl AsyncRead + Unpin)) -> Result<Option<Frame>> {
    match input.read_u8().await? {
        4 => Ok(None),
        tag => Ok(Some(Frame::read_body(tag, input).await?)),
    }
}

pub async fn write_heartbeat(output: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
    output.write_u8(4).await?;
    output.flush().await?;
    Ok(())
}

pub enum AttachmentEvent {
    Ready,
    Output(Vec<u8>),
}

/// Verify both directions before enabling input, then keep checking even when
/// the shell is idle or is producing continuous output on a one-way connection.
pub async fn attachment<F: Future<Output = Result<()>>>(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    input: tokio::sync::mpsc::UnboundedReceiver<Frame>,
    heartbeat: bool,
    event: impl Fn(AttachmentEvent) -> F,
) -> Result<u32> {
    attachment_with_probe(stream, input, heartbeat, None, event).await
}

/// Like [`attachment`], with an optional notifier that triggers an immediate round-trip probe.
pub async fn attachment_with_probe<F: Future<Output = Result<()>>>(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    mut input: tokio::sync::mpsc::UnboundedReceiver<Frame>,
    heartbeat: bool,
    probe_now: Option<Arc<Notify>>,
    event: impl Fn(AttachmentEvent) -> F,
) -> Result<u32> {
    use tokio::{sync::mpsc, time::sleep};

    let (mut reader, mut writer) = tokio::io::split(stream);
    let (probe, mut probes) = mpsc::channel(1);
    let acknowledged = Notify::new();
    let health = async {
        let mut ready = false;
        loop {
            if heartbeat {
                let limit = if ready {
                    KEEPALIVE_PROBE_TIMEOUT
                } else {
                    INITIAL_PROBE_TIMEOUT
                };
                timeout(limit, async {
                    probe.send(()).await?;
                    acknowledged.notified().await;
                    anyhow::Ok(())
                })
                .await
                .context("Terminal stream did not acknowledge the probe")??;
            }
            if !ready {
                event(AttachmentEvent::Ready).await?;
                ready = true;
            }
            if !heartbeat {
                return std::future::pending().await;
            }
            tokio::select! {
                _ = sleep(KEEPALIVE_INTERVAL) => {}
                _ = async {
                    match &probe_now {
                        Some(notify) => notify.notified().await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    };
    let send = async {
        loop {
            tokio::select! {
                Some(()) = probes.recv() => write_heartbeat(&mut writer).await?,
                frame = input.recv() => match frame {
                    Some(frame) => frame.write(&mut writer).await?,
                    None => bail!("Terminal closed"),
                },
            }
        }
    };
    let receive = async {
        loop {
            match read_frame(&mut reader).await? {
                None => acknowledged.notify_one(),
                Some(Frame::Data(bytes)) => event(AttachmentEvent::Output(bytes)).await?,
                Some(Frame::Exit(code)) => return Ok(code),
                Some(Frame::Resize(_)) => bail!("Unexpected terminal resize from peer"),
            }
        }
    };
    tokio::select! { result = receive => result, result = send => result, result = health => result }
}

/// Dropping the viewer detaches. Only an explicit end signal asks the host to kill the shell.
pub async fn client(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    input: async_channel::Receiver<Vec<u8>>,
    sizes: async_channel::Receiver<portable_pty::PtySize>,
    output: &async_channel::Sender<crate::pty::Output>,
    end: tokio::sync::oneshot::Receiver<()>,
) -> Result<u32> {
    super::run_client(stream, input, sizes, output, async {
        if end.await.is_err() {
            std::future::pending::<()>().await;
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::duplex, sync::mpsc};

    #[test]
    fn x11_requires_a_block_stream_listener() {
        let x11 = X11Forward { listener: [1; 16], cookie: Cookie([2; 16]), screen: 0 };
        let mut value = serde_json::to_value(x11).unwrap();
        assert_eq!(value, serde_json::json!({
            "listener": x11.listener, "cookie": x11.cookie, "screen": 0,
        }));
        // An unframed route must fail before opening a display.
        value["route"] = value.as_object_mut().unwrap().remove("listener").unwrap();
        assert!(serde_json::from_value::<X11Forward>(value).is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn output_without_a_probe_reply_does_not_mark_a_restored_terminal_ready() {
        let (viewer, mut gateway) = duplex(256);
        let (_input, keys) = mpsc::unbounded_channel();
        let (events, mut observed) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            attachment(viewer, keys, true, |e| {
                std::future::ready(events.send(e).map_err(Into::into))
            })
            .await
        });
        assert!(read_frame(&mut gateway).await.unwrap().is_none());
        Frame::Data(b"live output".to_vec())
            .write(&mut gateway)
            .await
            .unwrap();
        assert!(matches!(
            observed.recv().await,
            Some(AttachmentEvent::Output(_))
        ));
        assert!(
            task.await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("acknowledge")
        );
        assert!(observed.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_attachment_times_out_and_a_fresh_one_accepts_input() {
        for respond in [false, true] {
            let (viewer, mut gateway) = duplex(256);
            let (input, keys) = mpsc::unbounded_channel();
            let (events, mut observed) = mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                attachment(viewer, keys, true, |e| {
                    std::future::ready(events.send(e).map_err(Into::into))
                })
                .await
            });
            assert!(read_frame(&mut gateway).await.unwrap().is_none());
            write_heartbeat(&mut gateway).await.unwrap();
            assert!(matches!(
                observed.recv().await,
                Some(AttachmentEvent::Ready)
            ));
            assert!(read_frame(&mut gateway).await.unwrap().is_none());
            if !respond {
                assert!(task.await.unwrap().is_err());
                continue;
            }
            write_heartbeat(&mut gateway).await.unwrap();
            input.send(Frame::Data(b"after resume".to_vec())).unwrap();
            assert!(
                matches!(read_frame(&mut gateway).await.unwrap(), Some(Frame::Data(b)) if b == b"after resume")
            );
            Frame::Exit(0).write(&mut gateway).await.unwrap();
            assert_eq!(task.await.unwrap().unwrap(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn default_history_reader_accepts_slow_chunks_and_fails_on_stall() {
        let (mut viewer, mut gateway) = duplex(64);
        let writer = tokio::spawn(async move {
            gateway.write_u32(6).await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            gateway.write_all(b"abc").await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
            gateway.write_all(b"def").await.unwrap();
        });
        let history = read_history(&mut viewer).await.unwrap();
        writer.await.unwrap();
        assert_eq!(history, b"abcdef");

        let (mut viewer, mut gateway) = duplex(64);
        gateway.write_u32(6).await.unwrap();
        gateway.write_all(b"ab").await.unwrap();
        let err = read_history(&mut viewer).await.unwrap_err();
        assert!(err.is::<tokio::time::error::Elapsed>());
    }

    #[tokio::test(start_paused = true)]
    async fn on_demand_probe_verifies_live_stream_and_detects_stalled_stream_immediately() {
        let (viewer, mut gateway) = duplex(256);
        let (_input, keys) = mpsc::unbounded_channel();
        let (events, mut observed) = mpsc::unbounded_channel();
        let probe_now = Arc::new(Notify::new());
        let trigger = probe_now.clone();
        let task = tokio::spawn(async move {
            attachment_with_probe(viewer, keys, true, Some(trigger), |e| {
                std::future::ready(events.send(e).map_err(Into::into))
            })
            .await
        });
        assert!(read_frame(&mut gateway).await.unwrap().is_none());
        write_heartbeat(&mut gateway).await.unwrap();
        assert!(matches!(
            observed.recv().await,
            Some(AttachmentEvent::Ready)
        ));

        // Trigger an immediate liveness check well before the 10s keepalive interval.
        tokio::time::sleep(Duration::from_secs(1)).await;
        probe_now.notify_one();
        assert!(
            timeout(Duration::from_secs(1), read_frame(&mut gateway))
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        write_heartbeat(&mut gateway).await.unwrap();

        // A second on-demand probe without a reply fails after KEEPALIVE_PROBE_TIMEOUT.
        tokio::time::sleep(Duration::from_secs(1)).await;
        probe_now.notify_one();
        assert!(
            timeout(Duration::from_secs(1), read_frame(&mut gateway))
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        let err = task.await.unwrap().unwrap_err();
        assert!(err.is::<tokio::time::error::Elapsed>());
    }
}
