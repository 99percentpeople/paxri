//! One optional file connection per primary admission. Both endpoints validate its route
//! before sampling it, and only application streams opened after selection can use it.
mod probe;

use super::{Connections, NativeSession, NativeStream};
use crate::CONNECT_TIMEOUT;
use anyhow::{Context, Result};
use futures_util::StreamExt;
use iroh::{
    Endpoint, TransportAddr,
    endpoint::{Connection, PathId, RecvStream, SendStream},
};
use paxri_core::{
    StreamKind,
    connection::{PeerConnection, unix_time_ms},
    session::{FileDirection, IncomingStream, SizeHint},
};
use probe::{sample_client, sample_server};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Mutex as AsyncMutex, Semaphore, mpsc, watch},
    task::JoinSet,
    time::{Instant, timeout},
};

pub(in crate::gateway) const PROTOCOL: &[u8] = b"paxri/bulk/1";
pub(super) const PROBE: u8 = 0xf0;
const LARGE_FILE: u64 = 16 * 1024 * 1024;
const SETUP: Duration = Duration::from_secs(6);
const VALIDATE: Duration = Duration::from_millis(1200);
const COOLDOWN: Duration = Duration::from_secs(60);
const IDLE: Duration = Duration::from_secs(30);
const SCORE_LIFETIME: Duration = Duration::from_secs(120);
#[derive(Debug)]
pub(super) struct Bulk {
    endpoint: Endpoint,
    incoming: mpsc::Sender<IncomingStream<NativeSession>>,
    headers: Arc<Semaphore>,
    budget: Arc<Semaphore>,
    turn: Option<crate::gateway::turn::Network>,
    supported: watch::Sender<Option<bool>>,
    outgoing: AsyncMutex<()>,
    inbound: Semaphore,
    baseline_allowed: AtomicBool,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    link: Option<Arc<Link>>,
    attempted: Option<Instant>,
    received_attempt: Option<Instant>,
    candidate: usize,
}

#[derive(Debug)]
struct Link {
    conn: Connection,
    address: TransportAddr,
    since: i64,
    measured_at: Instant,
    upload: bool,
    download: bool,
    usage: Mutex<Usage>,
}

#[derive(Debug)]
struct Usage {
    count: usize,
    idle_since: Instant,
    draining: bool,
}

pub(super) struct Lease(Arc<Link>);

impl Drop for Lease {
    fn drop(&mut self) {
        let mut usage = self.0.usage.lock().expect("bulk stream count");
        usage.count -= 1;
        if usage.count == 0 {
            usage.idle_since = Instant::now();
        }
    }
}

impl Link {
    fn lease(self: &Arc<Self>) -> Option<Lease> {
        let mut usage = self.usage.lock().expect("bulk stream count");
        if usage.draining || self.conn.close_reason().is_some() {
            return None;
        }
        usage.count += 1;
        Some(Lease(self.clone()))
    }

    fn retire_if_idle(&self) -> bool {
        let mut usage = self.usage.lock().expect("bulk stream count");
        if usage.count == 0
            && (usage.idle_since.elapsed() >= IDLE || self.measured_at.elapsed() >= SCORE_LIFETIME)
        {
            usage.draining = true;
            return true;
        }
        false
    }
}

// Requests can be cancelled while opening, validating or sampling a candidate.
struct Candidate(Option<Connection>);
impl Drop for Candidate {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            conn.close(0u32.into(), b"unused bulk path");
        }
    }
}

fn selected(conn: &Connection) -> Option<TransportAddr> {
    conn.paths()
        .iter()
        .find(|p| p.is_selected())
        .map(|p| p.remote_addr().clone())
}

fn distinct(a: &TransportAddr, b: &TransportAddr) -> bool {
    match (a, b) {
        (TransportAddr::Ip(a), TransportAddr::Ip(b)) => a.ip() != b.ip(),
        _ => a != b,
    }
}

impl Bulk {
    pub(super) fn new(
        endpoint: Endpoint,
        incoming: mpsc::Sender<IncomingStream<NativeSession>>,
        headers: Arc<Semaphore>,
        budget: Arc<Semaphore>,
        turn: Option<crate::gateway::turn::Network>,
    ) -> Self {
        Self {
            endpoint,
            incoming,
            headers,
            budget,
            turn,
            supported: watch::channel(None).0,
            outgoing: Default::default(),
            inbound: Semaphore::new(1),
            baseline_allowed: false.into(),
            state: Default::default(),
        }
    }

    pub(super) fn set_supported(&self, supported: bool) {
        self.supported.send_replace(Some(supported));
    }

    async fn supports_bulk(&self) -> bool {
        let mut info = self.supported.subscribe();
        if let Some(supported) = *info.borrow_and_update() {
            return supported;
        }
        matches!(timeout(Duration::from_millis(350), info.wait_for(Option::is_some)).await,
            Ok(Ok(value)) if *value == Some(true))
    }

    fn live(&self) -> Option<Arc<Link>> {
        self.state
            .lock()
            .expect("bulk path")
            .link
            .clone()
            .filter(|l| l.conn.close_reason().is_none())
    }

    pub(super) fn status(&self, primary: &NativeSession) -> Option<PeerConnection> {
        let link = self.live()?;
        let n = link.usage.lock().expect("bulk stream count").count;
        let streams = (n > 0)
            .then_some((StreamKind::Files, n))
            .into_iter()
            .collect();
        Some(primary.physical_status(
            &link.conn,
            link.since,
            "File transfer connection",
            streams,
        ))
    }

    async fn candidates(&self, primary: &Connection) -> Vec<TransportAddr> {
        let Some(current) = selected(primary) else {
            return vec![];
        };
        let Some(info) = self.endpoint.remote_info(primary.remote_id()).await else {
            return vec![];
        };
        let paths = primary.paths();
        let loopback = matches!(&current, TransportAddr::Ip(main) if main.ip().is_loopback());
        let mut addrs: Vec<_> = info
            .into_addrs()
            .map(|info| info.into_addr())
            .filter(|addr| distinct(&current, addr))
            .filter(|addr| match addr {
                TransportAddr::Ip(sock) => {
                    sock.port() != 0
                        && !sock.ip().is_unspecified()
                        && !sock.ip().is_multicast()
                        && (loopback || !sock.ip().is_loopback())
                }
                TransportAddr::Relay(_) => true,
                TransportAddr::Custom(_) if crate::gateway::paths::kind(addr) == paxri_core::connection::PathKind::Direct =>
                    paths.iter().any(|p| p.remote_addr() == addr),
                TransportAddr::Custom(a) => self.turn.as_ref().is_some_and(|net| net.active(primary.remote_id(), a)),
                _ => false,
            })
            .collect();
        // Try live, validated alternatives before spending the comparison budget on old hints.
        addrs.sort_by_key(|addr| (
            !paths.iter().any(|p| p.remote_addr() == addr),
            crate::gateway::paths::kind(addr) != paxri_core::connection::PathKind::Direct,
            addr.clone(),
        ));
        addrs
    }
}

impl NativeSession {
    /// Ask for file size only when a fresh measurement can affect this transfer.
    async fn needs_file_size(&self) -> bool {
        self.bulk.supports_bulk().await
            && self.bulk.live().is_none()
            && !self
                .bulk
                .state
                .lock()
                .expect("bulk path")
                .attempted
                .is_some_and(|at| at.elapsed() < COOLDOWN)
            && !self.bulk.candidates(&self.conn).await.is_empty()
    }

    /// The caller supplies the direction and size of this file when known. All streams
    /// retain the logical session identity, including streams received on an auxiliary link.
    pub(super) async fn open_file(
        &self,
        direction: FileDirection,
        hint: SizeHint,
    ) -> Result<NativeStream> {
        let size = match hint {
            SizeHint::Known(bytes) => bytes,
            SizeHint::Lookup(lookup) => {
                if self.needs_file_size().await {
                    timeout(Duration::from_secs(2), lookup).await.ok().flatten()
                } else {
                    None
                }
            }
        };
        if size.is_some_and(|bytes| bytes < LARGE_FILE)
            || (size.is_none() && self.bulk.live().is_none())
        {
            return self.open_on(&self.conn, StreamKind::Files, None).await;
        }
        let upload = direction == FileDirection::Upload;
        if self.bulk.supports_bulk().await {
            if size.is_some_and(|n| n >= LARGE_FILE) && self.bulk.live().is_none() {
                // Concurrent file opens share preparation. Cancellation closes only the candidate.
                let setup = timeout(SETUP, async {
                    let _guard = self.bulk.outgoing.lock().await;
                    if self.bulk.live().is_none() {
                        tokio::select! {
                            _ = self.conn.closed() => anyhow::bail!("primary closed"),
                            result = self.prepare_bulk(upload) => result?,
                        }
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await;
                if !matches!(setup, Ok(Ok(()))) {
                    log::debug!("file path preparation: {setup:?}");
                }
            }
            if let Some(link) = self.bulk.live()
                && link.measured_at.elapsed() < SCORE_LIFETIME
                && (if upload { link.upload } else { link.download })
                && selected(&link.conn).as_ref() == Some(&link.address)
                && selected(&self.conn).is_some_and(|p| distinct(&p, &link.address))
                && let Some(lease) = link.lease()
                && let Ok(Ok(stream)) = timeout(Duration::from_secs(2), async {
                    let mut stream = self
                        .open_on(&link.conn, StreamKind::Files, Some(lease))
                        .await?;
                    anyhow::ensure!(
                        stream.read_u8().await? == 1,
                        "file path closed before dispatch"
                    );
                    Ok::<_, anyhow::Error>(stream)
                })
                .await
            {
                return Ok(stream);
            }
        }
        self.open_on(&self.conn, StreamKind::Files, None).await
    }

    async fn prepare_bulk(&self, upload: bool) -> Result<()> {
        let pool = &self.bulk;
        let candidates = pool.candidates(&self.conn).await;
        if candidates.is_empty() {
            return Ok(());
        }
        let _budget = pool.budget.try_acquire()?;
        let start = {
            let mut state = pool.state.lock().expect("bulk path");
            if state.attempted.is_some_and(|at| at.elapsed() < COOLDOWN) {
                return Ok(());
            }
            state.attempted = Some(Instant::now());
            let start = state.candidate % candidates.len();
            state.candidate = start + 1;
            start
        };
        let peer = self.conn.remote_id();
        let conn = pool.endpoint.connect(peer, PROTOCOL).await?;
        let mut candidate = Candidate(Some(conn.clone()));
        let (mut tx, mut rx) = conn.open_bi().await?;
        tx.write_all(&self.token).await?;
        anyhow::ensure!(rx.read_u8().await? == 1, "peer declined file path");

        let mut found = None;
        for addr in candidates
            .iter()
            .cycle()
            .skip(start)
            .take(candidates.len().min(3))
        {
            if !pool
                .endpoint
                .prefer_connection_path(&conn, addr.clone())
                .await
            {
                continue;
            }
            let valid = async {
                let mut updates = std::pin::pin!(conn.paths_stream());
                while let Some(paths) = updates.next().await {
                    if let Some(path) = paths
                        .iter()
                        .find(|p| p.is_selected() && p.remote_addr() == addr)
                    {
                        // noq exposes the numeric wire path ID through Display and From<u32>.
                        return Ok::<_, anyhow::Error>(path.id().to_string().parse::<u32>()?);
                    }
                }
                anyhow::bail!("file path closed");
            };
            if let Ok(Ok(id)) = timeout(VALIDATE, valid).await {
                found = Some((id, addr.clone()));
                break;
            }
        }
        let (id, addr) = found.context("no validated alternate path")?;
        tx.write_u32(id).await?;
        anyhow::ensure!(rx.read_u8().await? == 1, "peer did not validate file path");
        let (mut base_tx, mut base_rx) = self.conn.open_bi().await?;
        base_tx.write_u8(PROBE).await?;
        let interactive = self
            .activity
            .lock()
            .expect("session activity")
            .keys()
            .any(|k| {
                matches!(
                    k,
                    StreamKind::Terminal
                        | StreamKind::Command
                        | StreamKind::ForwardedTcp
                        | StreamKind::Services
                )
            });
        let primary = sample_client(&mut base_tx, &mut base_rx, self, interactive).await?;
        let other = sample_client(&mut tx, &mut rx, self, interactive).await?;
        log::debug!("file path samples, primary {primary:?}, candidate {other:?}");
        let up = other[0].prefer_to(&primary[0]);
        let down = other[1].prefer_to(&primary[1]);
        anyhow::ensure!(
            if upload { up } else { down },
            "alternate has no sustained throughput gain"
        );
        anyhow::ensure!(
            selected(&conn).as_ref() == Some(&addr)
                && selected(&self.conn).is_some_and(|p| distinct(&p, &addr)),
            "paths converged during measurement"
        );
        tx.write_u8(u8::from(up) | (u8::from(down) << 1)).await?;
        anyhow::ensure!(
            rx.read_u8().await? == 1,
            "peer did not accept measured path"
        );
        self.install_bulk(conn, addr, up, down)?;
        candidate.0.take();
        Ok(())
    }

    pub(super) async fn serve_primary_probe(&self, mut tx: SendStream, mut rx: RecvStream) {
        // Only admit a bounded baseline sample during a live auxiliary handshake.
        if self.bulk.inbound.available_permits() != 0 {
            return;
        }
        if !self.bulk.baseline_allowed.swap(false, Ordering::AcqRel) {
            return;
        }
        let _ = timeout(SETUP, sample_server(&mut tx, &mut rx)).await;
    }

    fn install_bulk(
        &self,
        conn: Connection,
        address: TransportAddr,
        upload: bool,
        download: bool,
    ) -> Result<()> {
        let link = Arc::new(Link {
            conn,
            address,
            upload,
            download,
            since: unix_time_ms(),
            measured_at: Instant::now(),
            usage: Mutex::new(Usage {
                count: 0,
                idle_since: Instant::now(),
                draining: false,
            }),
        });
        {
            let mut state = self.bulk.state.lock().expect("bulk path");
            anyhow::ensure!(
                self.conn.close_reason().is_none()
                    && state
                        .link
                        .as_ref()
                        .is_none_or(|old| old.conn.close_reason().is_some()),
                "file path already retired or occupied"
            );
            state.link = Some(link.clone());
        }
        let log = self.journal.for_link(&link.conn, link.since);
        self.observe_routes(link.conn.clone(), log, "File-transfer connection");
        let session = self.clone();
        tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            let mut tick = tokio::time::interval(IDLE / 4);
            loop {
                tokio::select! {
                    _ = session.conn.closed() => break,
                    _ = session.bulk.incoming.closed() => break,
                    _ = tick.tick() => if link.retire_if_idle() { break },
                    _ = tasks.join_next(), if !tasks.is_empty() => {},
                    stream = link.conn.accept_bi() => {
                        let Ok((mut tx, mut rx)) = stream else { break };
                        let Ok(permit) = session.bulk.headers.clone().try_acquire_owned() else { continue };
                        let link = link.clone();
                        let session = session.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            if matches!(timeout(CONNECT_TIMEOUT, StreamKind::read(&mut rx)).await, Ok(Ok(StreamKind::Files))) {
                                let Some(lease) = link.lease() else { return };
                                if tx.write_u8(1).await.is_err() { return; }
                                let stream = session.stream(
                                    StreamKind::Files,
                                    rx,
                                    tx,
                                    Some(lease),
                                    super::stream_priority(StreamKind::Files),
                                );
                                let _ = session.bulk.incoming.send(IncomingStream { session: session.clone(), kind: StreamKind::Files, stream }).await;
                            }
                        });
                    }
                }
            }
            link.conn.close(0u32.into(), b"file path retired");
            let mut state = session.bulk.state.lock().expect("bulk path");
            if state
                .link
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &link))
            {
                state.link = None;
            }
        });
        Ok(())
    }
}

impl Connections {
    pub(super) async fn accept_bulk(&self, conn: Connection) -> Result<()> {
        let mut candidate = Candidate(Some(conn.clone()));
        let peer = conn.remote_id();
        let session = self
            .paired_slot(peer)?
            .live()
            .context("missing primary session")?;
        let pool = &session.bulk;
        let _inbound = pool.inbound.try_acquire()?;
        let _budget = pool.budget.try_acquire()?;
        let accept = async {
            pool.baseline_allowed.store(false, Ordering::Release);
            let (mut tx, mut rx) = conn.accept_bi().await?;
            let mut token = [0; 16];
            rx.read_exact(&mut token).await?;
            anyhow::ensure!(
                token == session.token && self.local_info.borrow().capabilities.bulk_paths,
                "file path is not bound to this admission"
            );
            anyhow::ensure!(pool.live().is_none(), "file connection already active");
            // In a simultaneous dial the smaller identity keeps its outgoing attempt.
            anyhow::ensure!(
                pool.endpoint.id() > peer || pool.outgoing.try_lock().is_ok(),
                "simultaneous file path"
            );
            {
                let mut state = pool.state.lock().expect("bulk path");
                anyhow::ensure!(
                    !state
                        .received_attempt
                        .is_some_and(|at| at.elapsed() < COOLDOWN),
                    "file probe cooling down"
                );
                state.received_attempt = Some(Instant::now());
            }
            tx.write_u8(1).await?;
            let id = PathId::from(rx.read_u32().await?);
            let mut updates = std::pin::pin!(conn.paths_stream());
            let addr = loop {
                let paths = updates.next().await.context("file path closed")?;
                if let Some(path) = paths.iter().find(|path| path.id() == id) {
                    break path.remote_addr().clone();
                }
            };
            anyhow::ensure!(
                pool.endpoint
                    .prefer_connection_path(&conn, addr.clone())
                    .await
            );
            let mut selected_updates = std::pin::pin!(conn.paths_stream());
            loop {
                let paths = selected_updates.next().await.context("file path closed")?;
                if paths.iter().any(|p| p.id() == id && p.is_selected()) {
                    break;
                }
            }
            anyhow::ensure!(
                selected(&session.conn).is_some_and(|p| distinct(&p, &addr)),
                "file path matches primary"
            );
            pool.baseline_allowed.store(true, Ordering::Release);
            tx.write_u8(1).await?;
            sample_server(&mut tx, &mut rx).await?;
            let flags = rx.read_u8().await?;
            anyhow::ensure!(
                (1..=3).contains(&flags)
                    && selected(&conn).as_ref() == Some(&addr)
                    && selected(&session.conn).is_some_and(|p| distinct(&p, &addr)),
                "invalid file path result"
            );
            session.install_bulk(conn.clone(), addr, flags & 2 != 0, flags & 1 != 0)?;
            tx.write_u8(1).await?;
            Ok(())
        };
        tokio::select! {
            _ = session.conn.closed() => anyhow::bail!("primary closed"),
            result = timeout(SETUP, accept) => result??,
        }
        candidate.0.take();
        Ok(())
    }
}
