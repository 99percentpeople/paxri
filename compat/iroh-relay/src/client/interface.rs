//! A native egress selection shared by relay dials and network-change observers.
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

/// A changing interface preference. The default uses normal platform routing.
#[derive(Debug, Clone, Default)]
pub struct InterfaceWatch(Option<watch::Receiver<Option<Arc<dyn DialInterface>>>>);

impl InterfaceWatch {
    /// Subscribe to the network owner's selected interface.
    pub fn new(receiver: watch::Receiver<Option<Arc<dyn DialInterface>>>) -> Self {
        Self(Some(receiver))
    }

    /// Read the latest binding and mark this version observed by this receiver.
    pub fn current(&mut self) -> Option<Arc<dyn DialInterface>> {
        self.0.as_mut().and_then(|r| r.borrow_and_update().clone())
    }

    /// Wait for a new binding. A fixed selection never signals another change.
    pub async fn changed(&mut self) {
        if let Some(rx) = &mut self.0
            && rx.changed().await.is_ok()
        {
            return;
        }
        std::future::pending().await
    }
}
