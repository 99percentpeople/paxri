use paxri_config::{Forward, ForwardProtocol, SocketProtocol};
use paxri_core::{PeerSession, Transport, reverse::PortListeners, tuning::LISTENER_RETRY_DELAY};
use paxri_native::gateway::NativeTransport;
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};
use tokio::{
    sync::{Semaphore, watch},
    task::JoinHandle,
};

#[derive(Clone, PartialEq, Eq)]
struct Destination {
    peer: String,
    target: String,
    required_protocol: ForwardProtocol,
}

impl From<&Forward> for Destination {
    fn from(rule: &Forward) -> Self {
        Self {
            peer: rule.peer.clone(),
            target: rule.target.clone(),
            required_protocol: rule.peer_protocol(),
        }
    }
}

pub(super) struct LocalListener {
    pub address: SocketAddr,
    route: watch::Sender<Destination>,
    tasks: BTreeMap<SocketProtocol, JoinHandle<()>>,
}

impl LocalListener {
    pub fn new(address: SocketAddr, rule: &Forward) -> Self {
        let (route, _) = watch::channel(Destination::from(rule));
        Self {
            address,
            route,
            tasks: BTreeMap::new(),
        }
    }

    pub fn update_destination(&self, rule: &Forward) {
        let next = Destination::from(rule);
        self.route.send_if_modified(|route| {
            if *route == next {
                return false;
            }
            *route = next;
            true
        });
    }

    pub fn add_sockets(
        &mut self,
        sockets: PortListeners,
        transport: &Arc<NativeTransport>,
        slots: &Arc<Semaphore>,
    ) {
        let address = sockets.address;
        if let Some(socket) = sockets.tcp {
            let destination = self.route.subscribe();
            let transport = transport.clone();
            let slots = slots.clone();
            self.tasks.insert(
                SocketProtocol::Tcp,
                tokio::spawn(async move {
                    loop {
                        let mut tcp = match socket.accept().await {
                            Ok((tcp, _)) => tcp,
                            Err(e) => {
                                log::warn!("accept on {address}: {e}");
                                tokio::time::sleep(LISTENER_RETRY_DELAY).await;
                                continue;
                            }
                        };
                        let Ok(permit) = slots.clone().try_acquire_owned() else {
                            continue;
                        };
                        let transport = transport.clone();
                        let route = destination.borrow().clone();
                        // An established TCP flow outlives pause/resume of its listener.
                        tokio::spawn(async move {
                            let _permit = permit;
                            let result = async {
                                let session = transport.session(&route.peer).await?;
                                let mut config = transport.subscribe_config();
                                let peer = session.peer_id();
                                let forward = async {
                                    transport
                                        .require_forward_protocol(&session, route.required_protocol)
                                        .await?;
                                    let mut stream = paxri_core::open_port(
                                        &session,
                                        &route.target,
                                        SocketProtocol::Tcp,
                                    )
                                    .await?;
                                    paxri_core::copy_forwarded_tcp(&mut tcp, &mut stream).await?;
                                    anyhow::Ok(())
                                };
                                tokio::select! {
                                    biased;
                                    _ = config.wait_for(|cfg| !cfg.allows_forwarding(&peer)) => Ok(()),
                                    result = forward => result,
                                }
                            }
                            .await;
                            if let Err(e) = result {
                                log::warn!("forward to {}/{}: {e:#}", route.peer, route.target);
                            }
                        });
                    }
                }),
            );
        }
        if let Some(socket) = sockets.udp {
            let mut destination = self.route.subscribe();
            let transport = transport.clone();
            let slots = slots.clone();
            self.tasks.insert(SocketProtocol::Udp, tokio::spawn(async move {
                loop {
                    let route = destination.borrow_and_update().clone();
                    let open = || {
                        let transport = transport.clone();
                        let peer = route.peer.clone();
                        let target = route.target.clone();
                        async move {
                            let session = transport.session(&peer).await?;
                            transport.require_forward_protocol(&session, ForwardProtocol::Udp).await?;
                            paxri_core::open_udp(&session, &target).await
                        }
                    };
                    tokio::select! {
                        biased;
                        closed = async { destination.wait_for(|r| r != &route).await.is_err() } => if closed { return; },
                        result = paxri_core::udp::listen(&socket, slots.clone(), open) => {
                            if let Err(e) = result {
                                log::warn!("UDP listener {address}: {e}");
                                tokio::time::sleep(LISTENER_RETRY_DELAY).await;
                            }
                        }
                    }
                }
            }));
        }
    }

    pub fn remove_unused(&mut self, protocol: ForwardProtocol) -> Vec<JoinHandle<()>> {
        self.tasks
            .extract_if(.., |p, _| !protocol.sockets().contains(p))
            .map(|(_, task)| task)
            .collect()
    }

    pub async fn stop(mut self) {
        stop_tasks(std::mem::take(&mut self.tasks).into_values()).await;
    }
}

pub(super) async fn stop_tasks(tasks: impl IntoIterator<Item = JoinHandle<()>>) {
    let tasks: Vec<_> = tasks.into_iter().collect();
    for task in &tasks {
        task.abort();
    }
    for task in tasks {
        let _ = task.await;
    }
}

impl Drop for LocalListener {
    fn drop(&mut self) {
        for task in self.tasks.values() {
            task.abort();
        }
    }
}
