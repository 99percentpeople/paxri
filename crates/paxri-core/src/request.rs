//! Bounded read-only requests on authenticated, already-online peers.
use crate::{PeerSession, StreamKind, Transport};
use anyhow::{Context, Error, Result, ensure};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    sync::Semaphore,
    time::{Instant, sleep, timeout, timeout_at},
};

pub const QUERY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_CONCURRENT_QUERIES: usize = 8;
const MAX_QUERIES_PER_PEER: usize = 2;
const RETRY_BACKOFF_MS: std::ops::RangeInclusive<u64> = 200..=400;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);

pub struct QueryLimits {
    global: Semaphore,
    peers: Mutex<BTreeMap<String, Weak<Semaphore>>>,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            global: Semaphore::new(MAX_CONCURRENT_QUERIES),
            peers: Mutex::new(BTreeMap::new()),
        }
    }
}

impl QueryLimits {
    fn for_peer(&self, peer_id: &str) -> Arc<Semaphore> {
        let mut peers = self.peers.lock().expect("peer query limits");
        if let Some(slots) = peers.get(peer_id).and_then(Weak::upgrade) {
            return slots;
        }
        peers.retain(|_, slots| slots.strong_count() > 0);
        let slots = Arc::new(Semaphore::new(MAX_QUERIES_PER_PEER));
        peers.insert(peer_id.to_owned(), Arc::downgrade(&slots));
        slots
    }
}

pub trait QueryTransport: Transport {
    fn query_limits(&self) -> &QueryLimits;
    /// Look up a paired identity on each attempt, including after a connection was replaced.
    fn online_by_id(&self, peer_id: &str) -> Result<Self::Session>;
}

fn interrupted_io(error: &Error) -> bool {
    use io::ErrorKind::*;
    error.is::<tokio::time::error::Elapsed>()
        || error.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                UnexpectedEof
                    | BrokenPipe
                    | ConnectionReset
                    | ConnectionAborted
                    | ConnectionRefused
                    | NotConnected
                    | TimedOut
                    | Interrupted
                    | NetworkDown
                    | NetworkUnreachable
                    | HostUnreachable
            )
        })
}

/// Only protocol reads may use this executor. Dropping the future cancels the entire
/// query, including a queued permit, the current stream or a scheduled retry.
pub async fn read_only<T: QueryTransport, R, F: Future<Output = Result<R>>>(
    transport: &T,
    peer_id: &str,
    kind: StreamKind,
    exchange: impl Fn(<T::Session as PeerSession>::Stream) -> F,
) -> Result<R> {
    let deadline = Instant::now() + QUERY_TIMEOUT;
    let limits = transport.query_limits();
    let peer_slots = limits.for_peer(peer_id);
    let run = async {
        let mut retried = false;
        loop {
            let result = {
                let _peer = peer_slots.acquire().await?;
                let _global = limits.global.acquire().await?;
                ensure!(
                    Instant::now() < deadline,
                    "Peer query timed out in the queue"
                );
                let session = transport.online_by_id(peer_id)?;
                let attempt = async {
                    let stream = session.open(kind).await?;
                    exchange(stream).await
                };
                timeout(ATTEMPT_TIMEOUT, attempt)
                    .await
                    .context("Peer query attempt timed out")
                    .and_then(|result| result)
            };
            match result {
                Err(error) if !retried && interrupted_io(&error) => {
                    retried = true;
                    sleep(Duration::from_millis(fastrand::u64(RETRY_BACKOFF_MS))).await;
                }
                result => return result,
            }
        }
    };
    timeout_at(deadline, run)
        .await
        .context("Peer query timed out")?
}
