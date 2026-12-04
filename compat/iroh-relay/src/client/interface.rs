//! Native egress selection for relay dials and network-change observers.
use iroh_base::RelayUrl;
use iroh_dns::dns::DnsResolver;
use std::{fmt, io, net::SocketAddr, sync::Arc};
use tokio::sync::watch;

/// The resolver and socket binding for one network interface.
pub trait DialInterface: fmt::Debug + Send + Sync {
    /// Resolver to use for server hostnames on this network.
    fn resolver(&self) -> &DnsResolver;
    /// Configure a new socket before it is connected.
    fn bind(&self, socket: &socket2::Socket, destination: SocketAddr) -> io::Result<()>;
}

/// Supplies the currently preferred route separately for each relay.
pub trait RelayInterfaces: fmt::Debug + Send + Sync {
    /// Follow route changes for this relay.
    fn for_relay(&self, url: &RelayUrl) -> InterfaceWatch;
}

/// A changing interface preference. The default uses normal platform routing.
#[derive(Debug, Clone, Default)]
pub struct InterfaceWatch {
    receiver: Option<watch::Receiver<Option<Arc<dyn DialInterface>>>>,
    relays: Option<Arc<dyn RelayInterfaces>>,
    system_proxy: bool,
}

impl InterfaceWatch {
    /// Subscribe to one destination's selected interface.
    pub fn new(receiver: watch::Receiver<Option<Arc<dyn DialInterface>>>) -> Self {
        Self {
            receiver: Some(receiver),
            ..Default::default()
        }
    }

    /// Resolve the preference when the destination relay becomes known.
    pub fn per_relay(relays: Arc<dyn RelayInterfaces>) -> Self {
        Self {
            relays: Some(relays),
            ..Default::default()
        }
    }

    /// Use the platform HTTP proxy on an unbound system route.
    pub fn with_system_proxy(mut self) -> Self {
        self.system_proxy = true;
        self
    }

    pub(super) fn uses_system_proxy(&self) -> bool {
        self.system_proxy
    }

    /// Bind a relay actor and its reconnect notifications to the same destination.
    pub fn for_relay(&self, url: &RelayUrl) -> Self {
        self.relays
            .as_ref()
            .map_or_else(|| self.clone(), |r| r.for_relay(url))
    }

    /// Read the latest binding and acknowledge this version.
    pub fn current(&mut self) -> Option<Arc<dyn DialInterface>> {
        self.receiver
            .as_mut()
            .and_then(|r| r.borrow_and_update().clone())
    }

    /// Wait for a new binding. A fixed selection never signals another change.
    pub async fn changed(&mut self) {
        if let Some(rx) = &mut self.receiver
            && rx.changed().await.is_ok()
        {
            return;
        }
        std::future::pending().await
    }
}
