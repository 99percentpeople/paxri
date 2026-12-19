use anyhow::{Result, bail, ensure};
use paxri_control::{Direction, PeerForward, forwarding};
use paxri_core::{
    PeerSession, StreamKind, Transport,
    request::{QUERY_TIMEOUT, QueryLimits, QueryTransport},
};
use paxri_terminal::managed;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, DuplexStream, duplex},
    sync::mpsc,
    time::Instant,
};

struct Peer {
    limits: QueryLimits,
    generation: AtomicUsize,
    streams: mpsc::UnboundedSender<(usize, StreamKind, DuplexStream)>,
}

#[derive(Clone)]
struct Session {
    id: String,
    generation: usize,
    streams: mpsc::UnboundedSender<(usize, StreamKind, DuplexStream)>,
}

impl PeerSession for Session {
    type Stream = DuplexStream;
    fn peer_id(&self) -> String {
        self.id.clone()
    }
    async fn open(&self, request: impl Into<paxri_core::session::StreamRequest> + Send) -> Result<Self::Stream> {
        let kind = request.into().kind();
        let (client, server) = duplex(4096);
        self.streams.send((self.generation, kind, server)).unwrap();
        Ok(client)
    }
}

impl Transport for Peer {
    type Session = Session;
    async fn session(&self, _: &str) -> Result<Session> {
        bail!("A directory refresh must not dial")
    }
}

impl QueryTransport for Peer {
    fn query_limits(&self) -> &QueryLimits {
        &self.limits
    }
    fn online_by_id(&self, id: &str) -> Result<Session> {
        let generation = self.generation.load(Ordering::SeqCst);
        ensure!(generation > 0, "Device is no longer paired");
        Ok(Session {
            id: id.to_owned(),
            generation,
            streams: self.streams.clone(),
        })
    }
}

impl Peer {
    fn new() -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<(usize, StreamKind, DuplexStream)>,
    ) {
        let (streams, rx) = mpsc::unbounded_channel();
        let peer = Self {
            limits: QueryLimits::default(),
            generation: AtomicUsize::new(1),
            streams,
        };
        (Arc::new(peer), rx)
    }

    async fn list(self: Arc<Self>, kind: StreamKind) -> Result<usize> {
        match kind {
            StreamKind::ManagedTerminal => Ok(managed::list(self.as_ref(), "peer").await?.len()),
            StreamKind::ForwardRules => {
                let session = self.online_by_id("peer")?;
                Ok(
                    forwarding::query(self.as_ref(), "Desk", session, PeerForward::List)
                        .await?
                        .len(),
                )
            }
            _ => unreachable!(),
        }
    }
}

async fn read_list(stream: &mut DuplexStream, kind: StreamKind) -> Result<()> {
    match kind {
        StreamKind::ManagedTerminal => assert!(matches!(
            managed::read(stream).await?,
            managed::Request::List
        )),
        StreamKind::ForwardRules => assert!(matches!(
            forwarding::receive(stream).await?,
            PeerForward::List
        )),
        _ => unreachable!(),
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn both_lists_retry_a_lost_reply_on_the_current_connection() -> Result<()> {
    for kind in [StreamKind::ManagedTerminal, StreamKind::ForwardRules] {
        let (peer, mut streams) = Peer::new();
        let list = tokio::spawn(peer.clone().list(kind));
        let (generation, first_kind, mut first) = streams.recv().await.unwrap();
        assert_eq!((generation, first_kind), (1, kind));
        read_list(&mut first, kind).await?;
        peer.generation.store(2, Ordering::SeqCst);
        drop(first);
        let (generation, retry_kind, mut second) = streams.recv().await.unwrap();
        assert_eq!((generation, retry_kind), (2, kind));
        read_list(&mut second, kind).await?;
        match kind {
            StreamKind::ManagedTerminal => {
                managed::write(&mut second, &Ok::<Vec<managed::Key>, String>(vec![])).await?
            }
            StreamKind::ForwardRules => {
                forwarding::reply(&mut second, Ok(Default::default())).await?
            }
            _ => unreachable!(),
        }
        assert_eq!(list.await??, 0);
        assert!(streams.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn rejections_and_invalid_replies_end_without_a_retry() -> Result<()> {
    for kind in [StreamKind::ManagedTerminal, StreamKind::ForwardRules] {
        let (peer, mut streams) = Peer::new();
        let list = tokio::spawn(peer.list(kind));
        let (_, _, mut stream) = streams.recv().await.unwrap();
        read_list(&mut stream, kind).await?;
        match kind {
            StreamKind::ManagedTerminal => {
                managed::write(&mut stream, &Err::<Vec<managed::Key>, _>("declined")).await?;
                assert!(list.await?.unwrap_err().is::<managed::Rejected>());
            }
            StreamKind::ForwardRules => {
                stream.write_u32(0).await?;
                assert!(
                    format!("{:#}", list.await?.unwrap_err())
                        .contains("invalid management frame length")
                );
            }
            _ => unreachable!(),
        }
        assert!(streams.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn canceled_or_revoked_queries_release_the_retry() -> Result<()> {
    for cancel in [false, true] {
        let (peer, mut streams) = Peer::new();
        let list = tokio::spawn(peer.clone().list(StreamKind::ManagedTerminal));
        let (_, kind, mut stream) = streams.recv().await.unwrap();
        read_list(&mut stream, kind).await?;
        drop(stream);
        tokio::task::yield_now().await;
        if cancel {
            list.abort();
            assert!(list.await.unwrap_err().is_cancelled());
        } else {
            peer.generation.store(0, Ordering::SeqCst);
            assert!(
                list.await?
                    .unwrap_err()
                    .to_string()
                    .contains("no longer paired")
            );
        }
        tokio::time::advance(QUERY_TIMEOUT).await;
        assert!(streams.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn silent_peer_shares_two_slots_and_queue_time_consumes_the_deadline() {
    let (peer, streams) = Peer::new();
    let start = Instant::now();
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..12 {
        requests.spawn(peer.clone().list(StreamKind::ManagedTerminal));
    }
    // The remote ends stay open in the channel and never reply.
    tokio::task::yield_now().await;
    assert_eq!(streams.len(), 2);
    while let Some(result) = requests.join_next().await {
        assert!(format!("{:#}", result.unwrap().unwrap_err()).contains("timed out"));
    }
    assert!(
        start.elapsed() >= QUERY_TIMEOUT
            && start.elapsed() <= QUERY_TIMEOUT + Duration::from_millis(1)
    );
    assert_eq!(streams.len(), 6); // Two at the start and two more after each three-second attempt.
}

#[tokio::test(start_paused = true)]
async fn concurrent_identities_share_eight_network_slots_and_cancellation_releases_them()
-> Result<()> {
    let (peer, mut streams) = Peer::new();
    let mut requests = tokio::task::JoinSet::new();
    for number in 0..12 {
        let peer = peer.clone();
        requests
            .spawn(async move { managed::list(peer.as_ref(), &format!("peer-{number}")).await });
    }
    tokio::task::yield_now().await;
    assert_eq!(streams.len(), 8);
    requests.shutdown().await;
    while streams.try_recv().is_ok() {}

    let list = tokio::spawn(peer.list(StreamKind::ManagedTerminal));
    let (_, kind, mut stream) = streams.recv().await.unwrap();
    read_list(&mut stream, kind).await?;
    managed::write(&mut stream, &Ok::<Vec<managed::Key>, String>(vec![])).await?;
    assert_eq!(list.await??, 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_health_probe_stays_on_one_connection_and_accepts_a_definitive_refusal() -> Result<()> {
    let id = "ab".repeat(32);
    let granted = format!("version=1\n[peers.phone]\nendpoint_id='{id}'");
    for config in [None, Some("version=1"), Some(granted.as_str())] {
        let (peer, mut streams) = Peer::new();
        let session = peer.online_by_id("peer")?;
        let probe = tokio::spawn(async move { paxri_core::probe_connection(&session).await });
        let (_, kind, stream) = streams.recv().await.unwrap();
        assert_eq!(kind, StreamKind::Services);
        if let Some(config) = config {
            let config = Arc::new(paxri_config::parse(config).unwrap());
            paxri_core::serve_device_info(|| config, &id, stream).await?;
        }
        assert_eq!(probe.await?, config.is_some());
        assert!(streams.try_recv().is_err());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn lost_forward_create_reply_is_reported_once_and_rejection_is_definitive() -> Result<()> {
    for reject in [false, true] {
        let (peer, mut streams) = Peer::new();
        let session = peer.online_by_id("peer")?;
        let op = PeerForward::Create {
            paused: true,
            protocol: None,
            name: None,
            direction: Direction::Local,
            listen: "127.0.0.1:0".parse()?,
            target: "80".parse()?,
        };
        let change =
            tokio::spawn(
                async move { forwarding::query(peer.as_ref(), "Desk", session, op).await },
            );
        let (_, _, mut stream) = streams.recv().await.unwrap();
        assert!(matches!(
            forwarding::receive(&mut stream).await?,
            PeerForward::Create { paused: true, .. }
        ));
        if reject {
            forwarding::reply(&mut stream, Err(anyhow::anyhow!("declined"))).await?;
        }
        drop(stream);
        let error = format!("{:#}", change.await?.unwrap_err());
        assert_eq!(error.contains("outcome unknown"), !reject);
        assert_eq!(error.contains("declined"), reject);
        assert!(streams.try_recv().is_err());
    }
    Ok(())
}
