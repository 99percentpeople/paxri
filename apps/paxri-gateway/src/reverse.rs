use crate::STREAM_TIMEOUT;
use anyhow::{Context, Result, ensure};
use paxri_config::{Forward, ForwardProtocol, ListenPorts, SocketProtocol, TargetPorts};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{oneshot, watch},
    task::{JoinHandle, JoinSet},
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
    pub address: Option<String>,
    pub error: Option<String>,
}

pub struct RemoteForward {
    state: watch::Receiver<BindingState>,
    targets: Vec<watch::Sender<String>>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl RemoteForward {
    pub fn start(
        transport: Arc<NativeTransport>,
        rule: &Forward,
        routes: Routes,
    ) -> Self {
        let peer = rule.peer.clone();
        let listen = rule.listen.clone();
        let protocol = rule.protocol();
        let (state_tx, state) = watch::channel(BindingState::default());
        let (target_tx, targets): (Vec<_>, Vec<_>) = rule.target.iter().cloned().map(watch::channel).unzip();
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
                    result = bind(&transport, session, &listen, protocol, &routes, &targets) => result,
                };
                let error = match bound {
                    Ok((mut controls, bound)) => {
                        delay = 1;
                        state_tx.send_replace(BindingState {
                            address: Some(bound),
                            error: None,
                        });
                        let error = tokio::select! {
                            biased;
                            _ = &mut stop => None,
                            error = controls.failure() => Some(error),
                        };
                        controls.shutdown().await;
                        let Some(error) = error else { break };
                        error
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
            targets: target_tx,
            stop: stop_tx,
            task,
        }
    }

    pub fn state(&self) -> BindingState {
        self.state.borrow().clone()
    }
    pub fn set_targets(&self, targets: &TargetPorts) {
        for (sender, target) in self.targets.iter().zip(targets.iter()) {
            sender.send_if_modified(|current| {
                if current == target { return false; }
                current.clone_from(target);
                true
            });
        }
    }
    pub async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

struct Controls {
    tasks: JoinSet<Result<()>>,
    close: watch::Sender<()>,
}

impl Controls {
    async fn failure(&mut self) -> anyhow::Error {
        match self.tasks.join_next().await {
            Some(Ok(Err(error))) => error,
            Some(Err(error)) => error.into(),
            _ => anyhow::anyhow!("Peer closed the listener"),
        }
    }

    async fn shutdown(mut self) {
        drop(self.close);
        // A failed bind can leave other requests waiting for a reply. Bound the
        // entire drain, then let JoinSet cancel any outstanding requests.
        let _ = timeout(Duration::from_secs(2), async {
            while self.tasks.join_next().await.is_some() {}
        }).await;
    }
}

/// Each port uses the existing single-port control stream and its own route ID. Share
/// a deadline and retry loop so a failed port never leaves a partially active rule.
async fn bind(
    transport: &NativeTransport,
    session: NativeSession,
    listen: &ListenPorts,
    protocol: ForwardProtocol,
    routes: &Routes,
    targets: &[watch::Receiver<String>],
) -> Result<(Controls, String)> {
    timeout(STREAM_TIMEOUT, async {
        transport.require_forward_protocol(&session, protocol).await?;
        let (close, _) = watch::channel(());
        let mut controls = Controls { tasks: JoinSet::new(), close };
        let (ready, mut bound) = tokio::sync::mpsc::channel(listen.port_count());
        for (&address, target) in listen.iter().zip(targets) {
            let guard = routes.register(session.peer_id(), Target::Port(protocol, target.clone()))?;
            let mut closing = controls.close.subscribe();
            let session = session.clone();
            let ready = ready.clone();
            controls.tasks.spawn(async move {
                let mut stream = session.open(StreamKind::Listen).await?;
                let (mut rx, mut tx) = tokio::io::split(&mut stream);
                let actual = wire::request(&mut tx, &mut rx, address, guard.id, protocol).await
                    .with_context(|| format!("Remote listener {address}"))?;
                ready.send(actual).await?;
                tokio::select! {
                    _ = closing.changed() => {
                        // The peer acknowledges the FIN after releasing the listening socket.
                        let _ = stream.shutdown().await;
                        let _ = stream.read_u8().await;
                    }
                    _ = stream.read_u8() => anyhow::bail!("Peer closed listener {address}"),
                }
                drop(guard);
                anyhow::Ok(())
            });
        }
        let mut label = listen.to_string();
        for _ in listen.iter() {
            tokio::select! {
                biased;
                error = controls.failure() => {
                    controls.shutdown().await;
                    return Err(error);
                }
                Some(actual) = bound.recv() => {
                    if !listen.is_group() { label = actual.to_string(); }
                }
            }
        }
        Ok((controls, label))
    })
    .await
    .context("Remote listener request timed out")?
}
