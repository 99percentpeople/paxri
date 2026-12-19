use crate::{Gateway, Listener};
use anyhow::{Context, Result};
use paxri_config::{Forward, ForwardProtocol, SocketProtocol};
use paxri_core::{PeerSession, Transport, reverse::PortListeners, tuning::LISTENER_RETRY_DELAY};
use paxri_native::gateway::NativeTransport;
use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    task::JoinHandle,
};

#[derive(Clone, PartialEq, Eq)]
struct Destination {
    peer: String,
    target: String,
    required_protocol: ForwardProtocol,
}

impl Destination {
    fn new(rule: &Forward, target: &str) -> Self {
        Self {
            peer: rule.peer.clone(),
            target: target.to_owned(),
            required_protocol: rule.peer_protocol(),
        }
    }
}

struct LocalListener {
    address: SocketAddr,
    route: watch::Sender<Destination>,
    tasks: BTreeMap<SocketProtocol, JoinHandle<()>>,
}

impl LocalListener {
    fn new(address: SocketAddr, rule: &Forward, target: &str) -> Self {
        let (route, _) = watch::channel(Destination::new(rule, target));
        Self {
            address,
            route,
            tasks: BTreeMap::new(),
        }
    }

    fn update_destination(&self, rule: &Forward, target: &str) {
        let next = Destination::new(rule, target);
        self.route.send_if_modified(|route| {
            if *route == next {
                return false;
            }
            *route = next;
            true
        });
    }

    fn add_sockets(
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

    fn remove_unused(&mut self, protocol: ForwardProtocol) -> Vec<JoinHandle<()>> {
        self.tasks
            .extract_if(.., |p, _| !protocol.sockets().contains(p))
            .map(|(_, task)| task)
            .collect()
    }

    fn into_tasks(mut self) -> impl Iterator<Item = JoinHandle<()>> {
        std::mem::take(&mut self.tasks).into_values()
    }
}

/// One entry per listen port, always in the rule's order (including after a reorder).
#[derive(Default)]
pub(super) struct LocalGroup(Vec<LocalListener>);

impl LocalGroup {
    pub fn bound(&self, rule: &Forward) -> String {
        if rule.listen.is_group() { rule.listen.to_string() } else { self.0[0].address.to_string() }
    }

    pub async fn stop(self) {
        stop_tasks(self.0.into_iter().flat_map(LocalListener::into_tasks)).await;
    }

    pub fn install(
        &mut self,
        rule: &Forward,
        sockets: Vec<PortListeners>,
        gateway: &Gateway,
    ) -> Vec<JoinHandle<()>> {
        let mut old: BTreeMap<_, _> = self.0.drain(..).map(|l| (l.address, l)).collect();
        let mut retired = Vec::new();
        for (sockets, target) in sockets.into_iter().zip(rule.target.iter()) {
            let mut listener = if let Some(mut kept) = old.remove(&sockets.address) {
                kept.update_destination(rule, target);
                retired.extend(kept.remove_unused(rule.protocol()));
                kept
            } else {
                LocalListener::new(sockets.address, rule, target)
            };
            listener.add_sockets(sockets, &gateway.transport, &gateway.streams);
            self.0.push(listener);
        }
        retired.extend(old.into_values().flat_map(LocalListener::into_tasks));
        retired
    }
}

/// Snapshot the addresses and protocol tasks to reserve without holding the gateway lock.
/// An empty protocol list represents a port we can keep unchanged.
pub(super) struct BindPlan(Vec<(SocketAddr, Vec<SocketProtocol>)>);

impl BindPlan {
    pub fn new(rule: &Forward, current: Option<(&LocalGroup, &Forward)>) -> Self {
        let ports = rule.listen.iter().map(|&requested| {
            let mut address = requested;
            let mut missing = rule.protocol().sockets().to_vec();
            if let Some((group, prior)) = current {
                if requested.port() == 0 && prior.listen == rule.listen {
                    address = group.0[0].address;
                }
                if group.0.iter().any(|l| l.address == address) {
                    missing.retain(|p| !prior.protocol().sockets().contains(p));
                }
            }
            (address, missing)
        }).collect();
        Self(ports)
    }

    async fn try_bind(&self, name: &str) -> Result<Vec<PortListeners>, (SocketAddr, anyhow::Error)> {
        let mut sockets = Vec::with_capacity(self.0.len());
        for (address, protocols) in &self.0 {
            sockets.push(PortListeners::bind(*address, protocols).await
                .with_context(|| format!("bind forward {name} at {address}"))
                .map_err(|e| (*address, e))?);
        }
        Ok(sockets)
    }

    pub async fn bind(&self, name: &str) -> Result<Vec<PortListeners>> {
        self.try_bind(name).await.map_err(|(_, e)| e)
    }

    /// Switching between a wildcard and an interface may require releasing our own
    /// sockets first. With one IP per rule, no old socket is reused in that case.
    pub async fn reserve(&self, gateway: &Mutex<Gateway>, name: &str) -> Result<Reservation> {
        let (failed, error) = match self.try_bind(name).await {
            Ok(sockets) => return Ok(Reservation { sockets, restore: None }),
            Err((address, e)) if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse) => (address, e),
            Err((_, e)) => return Err(e),
        };
        let (old, restore) = {
            let mut g = gateway.lock().await;
            let Some(Listener::Local(group)) = g.listeners.get(name) else { return Err(error) };
            let prior = &g.config.forwards[name];
            let overlap = group.0.iter().any(|l| l.address.ip() != failed.ip() && l.address.port() == failed.port())
                && self.0.iter().any(|(address, protocols)| {
                    *address == failed && protocols.iter().any(|p| prior.protocol().sockets().contains(p))
                });
            if !overlap { return Err(error); }
            let restore = Self(group.0.iter().map(|l| (l.address, prior.protocol().sockets().to_vec())).collect());
            (g.listeners.remove(name).unwrap(), restore)
        };
        old.stop().await;
        match self.bind(name).await {
            Ok(sockets) => Ok(Reservation { sockets, restore: Some(restore) }),
            Err(e) => {
                restore.restore(gateway, name).await;
                Err(e)
            }
        }
    }

    async fn restore(self, gateway: &Mutex<Gateway>, name: &str) {
        let bound = self.bind(name).await;
        let mut g = gateway.lock().await;
        let listener = match bound {
            Ok(sockets) => g.start_listener(sockets, &g.config.forwards[name]),
            Err(e) => Listener::Failed(format!("Restoring forward: {e:#}")),
        };
        g.listeners.insert(name.to_owned(), listener);
    }
}

pub(super) struct Reservation {
    pub sockets: Vec<PortListeners>,
    restore: Option<BindPlan>,
}

impl Reservation {
    pub async fn rollback(self, gateway: &Mutex<Gateway>, name: &str) {
        drop(self.sockets);
        if let Some(plan) = self.restore { plan.restore(gateway, name).await; }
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
