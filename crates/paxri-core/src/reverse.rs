//! One control stream per remote listener and one data stream per TCP connection or UDP sender.
use super::{read_frame, write_frame};
use crate::{PeerSession, StreamKind};
use anyhow::{Context, Result, bail, ensure};
use paxri_config::{Config, ForwardProtocol, SocketProtocol};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use crate::tuning::LISTENER_RETRY_DELAY;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::sleep,
};

pub type ListenerId = [u8; 16];

pub struct PortListeners {
    pub address: SocketAddr,
    pub tcp: Option<TcpListener>,
    pub udp: Option<UdpSocket>,
}

impl PortListeners {
    pub async fn bind(listen: SocketAddr, protocols: &[SocketProtocol]) -> std::io::Result<Self> {
        let mut retries = 8;
        loop {
            let mut address = listen;
            let tcp = if protocols.contains(&SocketProtocol::Tcp) {
                let socket = TcpListener::bind(address).await?;
                address = socket.local_addr()?;
                Some(socket)
            } else { None };
            let udp = if protocols.contains(&SocketProtocol::Udp) {
                match UdpSocket::bind(address).await {
                    Ok(socket) => {
                        address = socket.local_addr()?;
                        Some(socket)
                    }
                    // The OS chooses an ephemeral TCP port independently of UDP.
                    Err(e) if tcp.is_some() && listen.port() == 0 && retries > 0
                        && e.kind() == std::io::ErrorKind::AddrInUse => {
                        retries -= 1;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            } else { None };
            return Ok(Self { address, tcp, udp });
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Listen {
    listen: SocketAddr,
    id: ListenerId,
    #[serde(default, skip_serializing_if = "ForwardProtocol::is_tcp")]
    protocol: ForwardProtocol,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Bound(SocketAddr),
    Error(String),
}

pub async fn request(
    send: &mut (impl AsyncWrite + Unpin),
    recv: &mut (impl AsyncRead + Unpin),
    listen: SocketAddr,
    id: ListenerId,
    protocol: ForwardProtocol,
) -> Result<SocketAddr> {
    write_frame(send, &Listen { listen, id, protocol }).await?;
    match read_frame(recv).await? {
        Reply::Bound(addr) => {
            ensure!(
                addr.ip() == listen.ip()
                    && addr.port() != 0
                    && (listen.port() == 0 || listen.port() == addr.port()),
                "Peer returned an unexpected listen address"
            );
            Ok(addr)
        }
        Reply::Error(error) => bail!("{error}"),
    }
}

pub async fn respond(
    send: &mut (impl AsyncWrite + Unpin),
    result: Result<SocketAddr, String>,
) -> Result<()> {
    let reply = match result {
        Ok(addr) => Reply::Bound(addr),
        Err(reason) => Reply::Error(reason),
    };
    write_frame(send, &reply).await
}

#[derive(Debug)]
pub struct Listeners {
    config: watch::Receiver<Arc<Config>>,
    listeners: Semaphore,
    streams: Arc<Semaphore>,
}

impl Listeners {
    pub fn new(config: watch::Receiver<Arc<Config>>, streams: Arc<Semaphore>) -> Self {
        Self::with_limit(
            config,
            streams,
            paxri_config::limits::DEFAULT_MAX_REVERSE_LISTENERS,
        )
    }

    pub fn with_limit(
        config: watch::Receiver<Arc<Config>>,
        streams: Arc<Semaphore>,
        max_listeners: usize,
    ) -> Self {
        Self {
            config,
            listeners: Semaphore::new(max_listeners.max(1)),
            streams,
        }
    }

    pub async fn serve<S: PeerSession>(&self, session: S, stream: S::Stream) -> Result<()> {
        let peer = session.peer_id();
        let mut config = self.config.clone();
        let (mut recv, mut send) = tokio::io::split(stream);
        let Listen { listen, id, protocol } = read_frame(&mut recv).await?;
        let allowed = |cfg: &Config| cfg.allows_forwarding(&peer);
        let binding = async {
            ensure!(
                allowed(&config.borrow_and_update()),
                "DENIED: port forwarding is not permitted"
            );
            let slot = self
                .listeners
                .try_acquire_many(protocol.sockets().len() as u32)
                .context("Remote listener limit reached")?;
            let listener = PortListeners::bind(listen, protocol.sockets())
                .await
                .with_context(|| format!("Bind {listen}"))?;
            Ok::<_, anyhow::Error>((listener, slot))
        }
        .await;
        let (listener, slot) = match binding {
            Ok(pair) => pair,
            Err(e) => {
                respond(&mut send, Err(format!("{e:#}"))).await?;
                send.shutdown().await?;
                return Ok(());
            }
        };
        respond(&mut send, Ok(listener.address)).await?;
        let mut flows = JoinSet::new();
        {
            let open_udp = || {
                let session = session.clone();
                async move {
                    let mut stream = session.open(StreamKind::ForwardedUdp).await?;
                    stream.write_all(&id).await?;
                    stream.flush().await?;
                    Ok(stream)
                }
            };
            let udp = async {
                match &listener.udp {
                    Some(socket) => crate::udp::listen(socket, self.streams.clone(), open_udp).await,
                    None => std::future::pending().await,
                }
            };
            tokio::pin!(udp);
            loop {
                let accept = async {
                    match &listener.tcp {
                        Some(socket) => socket.accept().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = recv.read_u8() => break,
                    changed = config.changed() => {
                        if changed.is_err() || !allowed(&config.borrow_and_update()) { break; }
                    }
                    result = &mut udp => { result?; break; }
                    _ = flows.join_next(), if !flows.is_empty() => {}
                    accepted = accept => {
                        let (mut tcp, _) = match accepted {
                            Ok(pair) => pair,
                            Err(e) => { log::warn!("accept on {listen}: {e}"); sleep(LISTENER_RETRY_DELAY).await; continue; }
                        };
                        let Ok(permit) = self.streams.clone().try_acquire_owned() else { continue };
                        let session = session.clone();
                        flows.spawn(async move {
                            let _permit = permit;
                            let mut stream = session.open(StreamKind::ForwardedTcp).await?;
                            stream.write_all(&id).await?;
                            stream.flush().await?;
                            crate::copy_forwarded_tcp(&mut tcp, &mut stream).await?;
                            Ok::<(), anyhow::Error>(())
                        });
                    }
                }
            }
        }
        drop(listener);
        drop(slot);
        send.shutdown().await?;
        while !flows.is_empty() {
            tokio::select! {
                biased;
                _ = config.wait_for(|cfg| !allowed(cfg)) => break,
                _ = flows.join_next() => {}
            }
        }
        Ok(())
    }
}
