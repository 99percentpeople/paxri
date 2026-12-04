//! The control protocol operates on one duplex stream per request.
use anyhow::Result;
use async_trait::async_trait;
use std::{fmt, path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

pub trait ControlIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ControlIo for T {}
pub type ControlStream = Box<dyn ControlIo>;

#[async_trait]
pub trait StreamConnector: fmt::Display + Send + Sync {
    async fn open_stream(&self) -> Result<ControlStream>;

    /// Stable discovery address, if other local clients can attach here.
    fn address(&self) -> Option<&Path> {
        None
    }
}

#[async_trait]
pub trait StreamAcceptor: Send {
    /// Cancellation-safe. None signals the end of the listener's lifetime.
    async fn accept_stream(&mut self) -> Result<Option<ControlStream>>;
}

#[derive(Clone)]
pub struct Endpoint {
    connector: Arc<dyn StreamConnector>,
    pub(crate) status_timeout_floor: Duration,
    pub(crate) legacy_delivery_ack: bool,
}

impl Endpoint {
    pub fn new(connector: impl StreamConnector + 'static) -> Self {
        Self {
            connector: Arc::new(connector),
            status_timeout_floor: Duration::ZERO,
            legacy_delivery_ack: false,
        }
    }

    pub fn with_status_timeout_floor(mut self, timeout: Duration) -> Self {
        self.status_timeout_floor = timeout;
        self
    }

    /// Earlier gateways chose the TCP trailer at startup before it could be negotiated.
    pub fn with_legacy_delivery_ack(mut self) -> Self {
        self.legacy_delivery_ack = true;
        self
    }

    pub async fn open_stream(&self) -> Result<ControlStream> {
        self.connector.open_stream().await
    }

    pub fn address(&self) -> Option<&Path> {
        self.connector.address()
    }
}

impl PartialEq for Endpoint {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.connector, &other.connector)
            || self
                .address()
                .zip(other.address())
                .is_some_and(|(a, b)| a == b)
    }
}
impl Eq for Endpoint {}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.connector.fmt(f)
    }
}
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
