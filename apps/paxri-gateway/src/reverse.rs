use crate::STREAM_TIMEOUT;
use anyhow::{Context, Result, ensure};
use paxri_config::{ForwardProtocol, SocketProtocol};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{oneshot, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use paxri_core::{
    PeerSession, StreamKind,
    reverse::{self as wire, ListenerId},
};
use paxri_native::gateway::{NativeSession, NativeTransport};

#[derive(Clone)]
enum Target {
    Port(ForwardProtocol, watch::Receiver<String>),
    Terminal(crate::terminal::forwarding::local::Endpoint, watch::Receiver<()>),
}
#[derive(Clone, Default)]
pub(crate) struct Routes(Arc<Mutex<BTreeMap<ListenerId, (String, Target)>>>);

pub(crate) struct Registration {
    pub(crate) id: ListenerId,
    routes: Routes,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.routes
            .0
            .lock()
            .expect("reverse routes")
            .remove(&self.id);
    }
}
impl Routes {
    pub(crate) fn register_terminal(&self, peer: &str, endpoint: crate::terminal::forwarding::local::Endpoint, ended: watch::Receiver<()>) -> Result<Registration> {
        self.register(peer.to_owned(), Target::Terminal(endpoint, ended))
    }
    fn register(&self, peer: String, targets: Target) -> Result<Registration> {
        let mut id = [0; 16];
        getrandom::fill(&mut id)
            .map_err(|e| anyhow::anyhow!("generate remote listener ID: {e}"))?;
        let mut routes = self.0.lock().expect("reverse routes");
        ensure!(!routes.contains_key(&id), "duplicate remote listener ID");
        routes.insert(id, (peer, targets));
        Ok(Registration {
            id,
            routes: self.clone(),
        })
    }
    pub async fn forward(
        &self,
        peer: &str,
        kind: StreamKind,
        config: watch::Receiver<Arc<paxri_config::Config>>,
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
    ) -> Result<()> {
        let mut id = [0; 16];
        timeout(STREAM_TIMEOUT, stream.read_exact(&mut id)).await??;
        ensure!(config.borrow().allows_forwarding(peer), "Port forwarding denied for this device");
        let target = self
            .0
            .lock()
            .expect("reverse routes")
            .get(&id)
            .filter(|(id, _)| id == peer)
            .map(|(_, target)| target.clone())
            .context("peer has no active reverse listener with this ID")?;
        match (target, kind) {
            (Target::Port(protocol, target), StreamKind::ForwardedTcp) if protocol.sockets().contains(&SocketProtocol::Tcp) => {
                let address = target.borrow().clone();
                let mut config = config;
                tokio::select! {
                    biased;
                    _ = config.wait_for(|cfg| !cfg.allows_forwarding(peer)) => Ok(()),
                    result = async {
                        let mut tcp = paxri_core::connect_tcp(&address).await?;
                        paxri_core::copy_forwarded_tcp(&mut tcp, &mut stream).await?;
                        Ok(())
                    } => result,
                }
            }
            (Target::Port(protocol, mut target), StreamKind::ForwardedUdp) if protocol.sockets().contains(&SocketProtocol::Udp) => {
                let address = target.borrow_and_update().clone();
                let mut config = config;
                tokio::select! {
                    biased;
                    _ = config.wait_for(|cfg| !cfg.allows_forwarding(peer)) => Ok(()),
                    _ = target.changed() => Ok(()),
                    result = async {
                        let socket = paxri_core::udp::connect(&address).await?;
                        paxri_core::udp::serve_target(stream, socket).await
                    } => Ok(result?),
                }
            }
            (Target::Terminal(endpoint, mut ended), StreamKind::ForwardedTcp) => {
                let mut config = config;
                tokio::select! {
                    biased;
                    _ = ended.changed() => Ok(()),
                    _ = config.wait_for(|cfg| !cfg.allows_forwarding(peer)) => Ok(()),
                    result = endpoint.serve(stream) => result,
                }
            }
            _ => anyhow::bail!("Forwarded stream protocol does not match this route"),
        }
    }
}

#[derive(Clone, Default)]
pub struct BindingState {
    pub address: Option<SocketAddr>,
    pub error: Option<String>,
}

pub struct RemoteForward {
    state: watch::Receiver<BindingState>,
    target: watch::Sender<String>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl RemoteForward {
    pub fn start(
        transport: Arc<NativeTransport>,
        peer: String,
        listen: SocketAddr,
        protocol: ForwardProtocol,
        target: String,
        routes: Routes,
    ) -> Self {
        let (state_tx, state) = watch::channel(BindingState::default());
        let (target_tx, targets) = watch::channel(target);
        let (stop_tx, mut stop) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut phases = transport.subscribe_phase_changes();
            let mut delay = 1;
            let mut initial_probe = true;
            loop {
                let session = match transport.online_session(&peer) {
                    Ok(session) => {
                        initial_probe = false;
                        session
                    }
                    Err(offline) => {
                        delay = 1;
                        let error = if std::mem::take(&mut initial_probe) {
                            match tokio::select! {
                                biased;
                                _ = &mut stop => break,
                                result = transport.probe_session(&peer) => result,
                            } {
                                Ok(session) => session,
                                Err(err) => {
                                    state_tx.send_replace(BindingState {
                                        address: None,
                                        error: Some(format!("{err:#}")),
                                    });
                                    tokio::select! {
                                        biased;
                                        _ = &mut stop => break,
                                        changed = phases.changed() => if changed.is_err() { break; },
                                    }
                                    continue;
                                }
                            }
                        } else {
                            state_tx.send_replace(BindingState {
                                address: None,
                                error: Some(format!("{offline:#}")),
                            });
                            tokio::select! {
                                biased;
                                _ = &mut stop => break,
                                changed = phases.changed() => if changed.is_err() { break; },
                            }
                            continue;
                        };
                        error
                    }
                };
                let bound = tokio::select! {
                    biased;
                    _ = &mut stop => break,
                    result = bind(&transport, session, listen, protocol, &routes, &targets) => result,
                };
                let error = match bound {
                    Ok((mut control, bound, _registration)) => {
                        delay = 1;
                        state_tx.send_replace(BindingState {
                            address: Some(bound),
                            error: None,
                        });
                        tokio::select! {
                            biased;
                            _ = &mut stop => {
                                // The peer acknowledges the FIN after releasing the listening socket.
                                let _ = control.shutdown().await;
                                let _ = timeout(Duration::from_secs(2), control.read_u8()).await;
                                break;
                            }
                            _ = control.read_u8() => anyhow::anyhow!("Peer closed the listener"),
                        }
                    }
                    Err(error) => error,
                };
                if transport.online_session(&peer).is_err() {
                    continue;
                }
                state_tx.send_replace(BindingState {
                    address: None,
                    error: Some(format!("{error:#}")),
                });
                tokio::select! {
                    biased;
                    _ = &mut stop => break,
                    _ = sleep(Duration::from_secs(delay)) => {}
                    changed = phases.changed() => if changed.is_err() { break; },
                }
                delay = (delay * 2).min(15);
            }
        });
        Self {
            state,
            target: target_tx,
            stop: stop_tx,
            task,
        }
    }

    pub fn state(&self) -> BindingState {
        self.state.borrow().clone()
    }
    pub fn set_target(&self, target: String) {
        self.target.send_if_modified(|current| {
            if current == &target { return false; }
            *current = target;
            true
        });
    }
    pub async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

async fn bind(
    transport: &NativeTransport,
    session: NativeSession,
    listen: SocketAddr,
    protocol: ForwardProtocol,
    routes: &Routes,
    targets: &watch::Receiver<String>,
) -> Result<(
    <NativeSession as PeerSession>::Stream,
    SocketAddr,
    Registration,
)> {
    timeout(STREAM_TIMEOUT, async {
        transport.require_forward_protocol(&session, protocol).await?;
        let guard = routes.register(session.peer_id(), Target::Port(protocol, targets.clone()))?;
        let mut stream = session.open(StreamKind::Listen).await?;
        let (mut rx, mut tx) = tokio::io::split(&mut stream);
        let bound = wire::request(&mut tx, &mut rx, listen, guard.id, protocol).await?;
        Ok((stream, bound, guard))
    })
    .await
    .context("Remote listener request timed out")?
}
