//! Paired application services over any backend that provides reliable duplex streams.
use crate::{
    reverse::Routes,
    terminal::{SessionTools, Terminals},
};
use std::sync::Arc;
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};
use paxri_config::Config;
use paxri_core::{reverse::Listeners, PeerSession, StreamKind, session::IncomingStream};

pub async fn serve<S: PeerSession>(
    mut incoming: mpsc::Receiver<IncomingStream<S>>,
    config: watch::Receiver<Arc<Config>>,
    routes: Routes,
    gateway: Arc<tokio::sync::Mutex<crate::Gateway>>,
    tools: SessionTools,
) {
    let (transport, keep_alive, limits, limit, slots) = {
        let state = gateway.lock().await;
        (
            state.transport.clone(),
            state.session_keep_alive.subscribe(),
            state.config.gateway.limits,
            state.incoming_streams.clone(),
            state.terminal_slots.clone(),
        )
    };
    let terminals = Arc::new(Terminals::new(
        config.clone(),
        tools,
        slots,
    ));
    let managed = Arc::new(crate::terminal::managed::Registry::new(transport, keep_alive));
    let listeners = Arc::new(Listeners::with_limit(
        config.clone(),
        limit.clone(),
        limits.max_reverse_listeners,
    ));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = tasks.join_next(), if !tasks.is_empty() => {}
            msg = incoming.recv() => {
                let Some(IncomingStream {session, kind, stream}) = msg else { break };
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue };
                let mut config = config.clone();
                let terminals = terminals.clone();
                let stream_slots = limit.clone();
                let managed = managed.clone();
                let listeners = listeners.clone();
                let routes = routes.clone();
                let gateway = gateway.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let peer = session.peer_id();
                    if !config.borrow().is_paired(&peer) {
                        return;
                    }
                    let result = match kind {
                        StreamKind::Services => paxri_core::serve(config, &peer, stream).await,
                        StreamKind::ManagedTerminal => managed.serve(&terminals, session, stream_slots, stream).await,
                        StreamKind::Terminal => Err(anyhow::anyhow!("Interactive shells require managed terminals")),
                        StreamKind::Command | StreamKind::Pipe => terminals.serve(peer.clone(), kind, stream).await,
                        StreamKind::Files => {
                            let allowed = crate::account::is_standard_user();
                            let granted = config.borrow_and_update().allows_commands(&peer);
                            match allowed {
                                Ok(allowed) => tokio::select! {
                                    biased;
                                    _ = config.wait_for(|cfg| !cfg.allows_commands(&peer)), if granted => Ok(()),
                                    result = paxri_control::files::serve_with_access(stream, allowed, granted) => result,
                                },
                                Err(e) => Err(e),
                            }
                        }
                        StreamKind::ForwardRules => crate::forward_management::serve(gateway, &session, stream).await,
                        StreamKind::Listen => listeners.serve(session, stream).await,
                        StreamKind::ForwardedTcp | StreamKind::ForwardedUdp => routes.forward(&peer, kind, config, stream).await,
                    };
                    if let Err(e) = result {
                        log::warn!("{} stream from {peer}: {e:#}", kind.label());
                    }
                });
            }
        }
    }
}
