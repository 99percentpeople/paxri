//! Private per-session routes for iroh. Only the authenticated control stream publishes addresses.
use paxri_core::tuning::relay::{INBOUND_DATAGRAMS, MAX_OUTBOUND_SOJOURN, OUTBOUND_DATAGRAMS};
use crate::gateway::stale_relay_datagram;
use super::allocation::{Allocation, Servers};
use anyhow::{Context as _, Result};
use iroh::endpoint::transports::{
    CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit,
};
use iroh_base::CustomAddr;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque, btree_map::Entry},
    io,
    net::{IpAddr, SocketAddr, SocketAddrV4},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    time::{interval, timeout},
};

pub(in crate::gateway) const ID: u64 = 0x7061_7872_6954;
const PROBE: &[u8; 6] = b"PTURN1";

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(in crate::gateway) struct Candidate {
    nonce: [u8; 16],
    pub(in crate::gateway) address: SocketAddrV4,
}

impl Candidate {
    pub(super) fn new(address: SocketAddr) -> Result<Self> {
        let SocketAddr::V4(address) = address else {
            anyhow::bail!("unsupported TURN address family");
        };
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce)?;
        Ok(Self { nonce, address })
    }

    pub(super) fn valid(&self) -> bool {
        let ip = self.address.ip();
        let [first, second, third, _] = ip.octets();
        self.address.port() > 1023
            && !ip.is_loopback()
            && !ip.is_private()
            && !ip.is_link_local()
            && !ip.is_documentation()
            && (1..224).contains(&first)
            && !matches!(
                (first, second, third),
                (100, 64..=127, _) | (198, 18..=19, _) | (192, 0, 0) | (192, 88, 99)
            )
    }

    pub(super) fn custom(&self) -> CustomAddr {
        let mut data = [0; 22];
        data[..16].copy_from_slice(&self.nonce);
        data[16..20].copy_from_slice(&self.address.ip().octets());
        data[20..].copy_from_slice(&self.address.port().to_be_bytes());
        CustomAddr::from_parts(ID, &data)
    }
}

pub(in crate::gateway) fn address(addr: &CustomAddr) -> Option<SocketAddrV4> {
    let data: &[u8; 22] = addr.data().try_into().ok()?;
    (addr.id() == ID).then(|| {
        SocketAddrV4::new(
            [data[16], data[17], data[18], data[19]].into(),
            u16::from_be_bytes([data[20], data[21]]),
        )
    })
}

struct Packet {
    remote: CustomAddr,
    data: Vec<u8>,
}

#[derive(Debug, Default)]
struct DropCounters {
    outbound_full: AtomicU64,
    outbound_stale: AtomicU64,
    inbound_full: AtomicU64,
}

impl DropCounters {
    fn note_outbound_full(&self, carrier: &paxri_config::Url, count: usize) {
        let previous = self.outbound_full.fetch_add(count as u64, Ordering::Relaxed);
        let n = previous + count as u64;
        if previous == 0 || previous / 100 != n / 100 {
            log::debug!(
                target: "paxri_native::gateway::turn",
                "TURN outbound queue full on {carrier}: {n} packets dropped"
            );
        }
    }

    fn note_outbound_stale(&self, carrier: &paxri_config::Url) {
        let n = self.outbound_stale.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n % 100 == 0 {
            log::debug!(
                target: "paxri_native::gateway::turn",
                "TURN outbound sojourn>{}ms on {carrier}: {n} stale packets dropped",
                MAX_OUTBOUND_SOJOURN.as_millis()
            );
        }
    }

    fn note_inbound_full(&self, carrier: &paxri_config::Url) {
        let n = self.inbound_full.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n % 100 == 0 {
            log::debug!(
                target: "paxri_native::gateway::turn",
                "TURN inbound queue full on {carrier}: {n} packets dropped"
            );
        }
    }
}

#[derive(Debug)]
struct Destination {
    peer: iroh::EndpointId,
    carrier: paxri_config::Url,
    local_ip: Option<IpAddr>,
    local_if: Option<u64>,
    drops: Arc<DropCounters>,
    packets: mpsc::Sender<(Instant, Vec<u8>)>,
}

impl Destination {
    fn enqueue(&self, contents: &[u8], segment_size: Option<usize>) {
        let now = Instant::now();
        let mut segments = contents.chunks(segment_size.unwrap_or(contents.len()).max(1));
        while let Some(segment) = segments.next() {
            if self.packets.try_send((now, segment.to_vec())).is_err() {
                self.drops.note_outbound_full(&self.carrier, 1 + segments.len());
                break;
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::gateway) struct Network {
    pub(super) servers: Servers,
    routes: Arc<Mutex<BTreeMap<CustomAddr, Destination>>>,
    inbound: mpsc::Sender<Packet>,
    receiver: Arc<Mutex<mpsc::Receiver<Packet>>>,
    published: n0_watcher::Watchable<Vec<CustomAddr>>,
}

impl Network {
    pub(super) fn new(servers: Servers) -> Self {
        let (inbound, receiver) = mpsc::channel(INBOUND_DATAGRAMS);
        Self {
            servers,
            routes: Default::default(),
            inbound,
            receiver: Arc::new(Mutex::new(receiver)),
            published: n0_watcher::Watchable::new(vec![]),
        }
    }

    pub(in crate::gateway) fn configured(
        settings: &paxri_config::turn::TurnSettings,
        no_relay: bool,
        directory: tokio::sync::watch::Receiver<paxri_config::nodes::DirectoryStatus>,
        routes: crate::gateway::egress::Routes,
    ) -> Option<Self> {
        if no_relay || !settings.enabled || settings.urls.as_ref().is_some_and(Vec::is_empty) {
            return None;
        }
        Some(Self::new(Servers::configured(
            settings, directory, routes,
        )))
    }

    #[cfg(test)]
    pub(in crate::gateway) fn active(&self, peer: iroh::EndpointId, addr: &CustomAddr) -> bool {
        self.routes
            .lock()
            .expect("TURN routes")
            .get(addr)
            .is_some_and(|d| d.peer == peer)
    }

    pub(in crate::gateway) fn can_allocate_auxiliary(&self) -> bool {
        self.servers.can_allocate(|_| true)
    }

    pub(in crate::gateway) fn carrier(
        &self,
        peer: iroh::EndpointId,
        addr: &CustomAddr,
    ) -> Option<paxri_config::Url> {
        self.routes
            .lock()
            .expect("TURN routes")
            .get(addr)
            .filter(|route| route.peer == peer)
            .map(|route| route.carrier.clone())
    }

    pub(in crate::gateway) fn local_ip(
        &self,
        peer: iroh::EndpointId,
        addr: &CustomAddr,
    ) -> Option<IpAddr> {
        self.routes
            .lock()
            .expect("TURN routes")
            .get(addr)
            .filter(|route| route.peer == peer)
            .and_then(|route| route.local_ip)
    }

    pub(in crate::gateway) fn local_interface(
        &self,
        peer: iroh::EndpointId,
        addr: &CustomAddr,
    ) -> Option<u64> {
        self.routes
            .lock()
            .expect("TURN routes")
            .get(addr)
            .filter(|route| route.peer == peer)
            .and_then(|route| route.local_if)
    }

    pub(super) fn register(
        &self,
        peer: iroh::EndpointId,
        candidate: Candidate,
        carrier: paxri_config::Url,
        local_ip: Option<IpAddr>,
        local_if: Option<u64>,
    ) -> Result<Route> {
        let addr = candidate.custom();
        let (tx, rx) = mpsc::channel(OUTBOUND_DATAGRAMS);
        let drops = Arc::new(DropCounters::default());
        let mut routes = self.routes.lock().expect("TURN routes");
        let Entry::Vacant(entry) = routes.entry(addr.clone()) else {
            anyhow::bail!("duplicate TURN candidate");
        };
        entry.insert(Destination {
            peer,
            carrier: carrier.clone(),
            local_ip: local_ip.map(|ip| ip.to_canonical()),
            local_if,
            drops: drops.clone(),
            packets: tx,
        });
        Ok(Route {
            network: self.clone(),
            remote: addr,
            carrier,
            drops,
            rx,
        })
    }
}

pub(super) struct Route {
    network: Network,
    remote: CustomAddr,
    carrier: paxri_config::Url,
    drops: Arc<DropCounters>,
    rx: mpsc::Receiver<(Instant, Vec<u8>)>,
}

impl Drop for Route {
    fn drop(&mut self) {
        self.network
            .routes
            .lock()
            .expect("TURN routes")
            .remove(&self.remote);
    }
}

fn probe_reply(buf: &[u8]) -> Option<[u8; 23]> {
    let mut packet: [u8; 23] = buf.try_into().ok()?;
    if &packet[..6] != PROBE || packet[6] != 0 {
        return None;
    }
    packet[6] = 1;
    Some(packet)
}

fn challenge() -> Result<[u8; 23]> {
    let mut packet = [0; 23];
    packet[..6].copy_from_slice(PROBE);
    getrandom::fill(&mut packet[7..])?;
    Ok(packet)
}

// Prove control of the advertised UDP address before forwarding any QUIC packet.
// The random challenge is sent only across the relay, never on the negotiation stream.
pub(super) async fn validate(allocation: &Allocation, peer: Candidate) -> Result<()> {
    let challenge = challenge()?;
    let mut expected = challenge;
    expected[6] = 1;
    let addr = SocketAddr::V4(peer.address);
    let (mut probes, mut received, mut replies) = (0u32, 0u32, 0u32);
    timeout(Duration::from_secs(5), async {
        let mut tick = interval(Duration::from_millis(300));
        let mut buf = [0; 2048];
        loop {
            tokio::select! {
                _ = tick.tick() => { allocation.socket.send_to(&challenge, addr).await.context("sending TURN challenge")?; probes += 1; }
                msg = allocation.socket.recv_from(&mut buf) => {
                    let (n, from) = msg.context("receiving TURN challenge")?;
                    if from != addr { continue; }
                    received += 1;
                    if buf[..n] == expected { return Ok(()); }
                    if let Some(reply) = probe_reply(&buf[..n]) { allocation.socket.send_to(&reply, addr).await.context("replying to TURN challenge")?; replies += 1; }
                }
            }
        }
    }).await.with_context(|| format!("no matching TURN challenge response in 5s: {probes} sent, {received} packets from peer, {replies} challenges answered"))?
}

impl Route {
    pub(super) async fn forward(&mut self, allocation: &Allocation, peer: Candidate) -> Result<()> {
        let addr = SocketAddr::V4(peer.address);
        let sender = async {
            while let Some((queued_at, data)) = self.rx.recv().await {
                // Drop stale backlog ahead of fresher packets so QUIC sees congestion promptly.
                if stale_relay_datagram(queued_at, Instant::now(), !self.rx.is_empty()) {
                    self.drops.note_outbound_stale(&self.carrier);
                    continue;
                }
                allocation.socket.send_to(&data, addr).await?;
            }
            anyhow::bail!("TURN route closed")
        };
        let receiver = async {
            let mut buf = vec![0; 65535];
            let mut tick = interval(Duration::from_secs(10));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut probes = PendingProbes::new();
            loop {
                let (n, from) = tokio::select! {
                    msg = allocation.socket.recv_from(&mut buf) => msg?,
                    _ = tick.tick() => {
                        let ping = challenge()?;
                        if !probes.record_sent(ping) {
                            anyhow::bail!("TURN route stopped responding");
                        }
                        allocation.socket.send_to(&ping, addr).await?;
                        continue;
                    }
                };
                if from != addr || n == 0 {
                    continue;
                }
                if n == 23 && buf.starts_with(PROBE) {
                    probes.accept_reply(&buf[..n]);
                    if let Some(reply) = probe_reply(&buf[..n]) {
                        allocation.socket.send_to(&reply, addr).await?;
                    }
                    continue;
                }
                let packet = Packet {
                    remote: self.remote.clone(),
                    data: buf[..n].to_vec(),
                };
                // Drop on congestion just as a bounded UDP socket would.
                match self.network.inbound.try_send(packet) {
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        anyhow::bail!("TURN endpoint closed")
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        self.drops.note_inbound_full(&self.carrier);
                    }
                    Ok(()) => {}
                }
            }
        };
        tokio::select! { result = sender => result, result = receiver => result }
    }
}

impl CustomTransport for Network {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        Ok(Box::new(self.clone()))
    }
}

impl CustomSender for Network {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        addr.id() == ID
    }

    fn poll_send(
        &self,
        _: &mut Context<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        tx: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        let routes = self.routes.lock().expect("TURN routes");
        // Expired paths can still receive QUIC loss probes until they are retired.
        if let Some(destination) = routes.get(dst) {
            destination.enqueue(tx.contents, tx.segment_size);
        }
        Poll::Ready(Ok(()))
    }

    fn is_path_recoverable(&self, addr: &CustomAddr, local_addrs: &[IpAddr]) -> bool {
        let routes = self.routes.lock().expect("TURN routes");
        let Some(destination) = routes.get(addr) else {
            return false;
        };
        local_ip_recoverable(destination.local_ip, local_addrs)
    }
}

impl CustomEndpoint for Network {
    fn max_transmit_segments(&self) -> std::num::NonZeroUsize {
        // iroh takes the minimum across transports, even while direct UDP is selected.
        paxri_core::tuning::TURN_MAX_TRANSMIT_SEGMENTS
    }

    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.published.watch()
    }
    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(self.clone())
    }
    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.receiver.lock().expect("TURN inbound queue");
        let mut count = 0;
        while count < bufs.len() {
            match rx.poll_recv(cx) {
                Poll::Ready(Some(packet)) => {
                    let len = packet.data.len();
                    if len > bufs[count].len() {
                        continue;
                    }
                    bufs[count][..len].copy_from_slice(&packet.data);
                    infos[count] = RecvInfo::new(packet.remote, None);
                    metas[count] = Default::default();
                    metas[count].len = len;
                    metas[count].stride = len;
                    count += 1;
                }
                Poll::Ready(None) => {
                    return Poll::Ready(Err(io::Error::other("TURN endpoint closed")));
                }
                Poll::Pending if count == 0 => return Poll::Pending,
                Poll::Pending => break,
            }
        }
        Poll::Ready(Ok(count))
    }
}

pub(in crate::gateway) fn local_ip_recoverable(
    local_ip: Option<IpAddr>,
    local_addrs: &[IpAddr],
) -> bool {
    let Some(ip) = local_ip.map(|ip| ip.to_canonical()) else {
        return true;
    };
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    // Only mark a bound IP unusable when the OS actually enumerated non-loopback
    // interfaces; restricted environments (such as mobile sandboxes) may report none.
    !local_addrs
        .iter()
        .any(|addr| !addr.to_canonical().is_loopback())
        || local_addrs.iter().any(|addr| addr.to_canonical() == ip)
}

struct PendingProbes {
    expected: VecDeque<[u8; 23]>,
    missed: u8,
}

impl PendingProbes {
    fn new() -> Self {
        Self {
            expected: VecDeque::with_capacity(3),
            missed: 0,
        }
    }

    fn record_sent(&mut self, mut ping: [u8; 23]) -> bool {
        if self.missed >= 3 {
            return false;
        }
        ping[6] = 1;
        if self.expected.len() == 3 {
            self.expected.pop_front();
        }
        self.expected.push_back(ping);
        self.missed += 1;
        true
    }

    fn accept_reply(&mut self, packet: &[u8]) -> bool {
        if self
            .expected
            .iter()
            .any(|expected| expected.as_slice() == packet)
        {
            self.expected.clear();
            self.missed = 0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_batches_keep_datagram_boundaries_and_count_unqueued_segments() {
        let (packets, mut received) = mpsc::channel(3);
        let destination = Destination {
            peer: iroh::SecretKey::generate().public(),
            carrier: "turn:relay.example:3478".parse().unwrap(),
            local_ip: None,
            local_if: None,
            drops: Default::default(),
            packets,
        };
        destination.enqueue(b"abcde", Some(2));
        assert_eq!(received.try_recv().unwrap().1, b"ab");
        assert_eq!(received.try_recv().unwrap().1, b"cd");
        assert_eq!(received.try_recv().unwrap().1, b"e");
        destination.enqueue(b"first", None);
        destination.enqueue(b"abcdefg", Some(2));
        assert_eq!(received.try_recv().unwrap().1, b"first");
        assert_eq!(received.try_recv().unwrap().1, b"ab");
        assert_eq!(received.try_recv().unwrap().1, b"cd");
        assert!(received.try_recv().is_err());
        assert_eq!(destination.drops.outbound_full.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn stale_outbound_packets_drop_only_when_newer_backlog_exists() {
        let now = Instant::now();
        let stale = now - MAX_OUTBOUND_SOJOURN - Duration::from_millis(1);
        let fresh = now - MAX_OUTBOUND_SOJOURN / 2;
        assert!(stale_relay_datagram(stale, now, true));
        assert!(!stale_relay_datagram(stale, now, false));
        assert!(!stale_relay_datagram(fresh, now, true));
    }

    #[test]
    fn custom_sender_recoverability_matches_bound_local_ip() {
        let network = Network::new(Servers::default());
        let peer = iroh::SecretKey::generate().public();
        let url: paxri_config::Url = "turn:relay.example:3478?transport=udp".parse().unwrap();
        let bound_ip: IpAddr = "192.0.2.10".parse().unwrap();
        let other_ip: IpAddr = "198.51.100.5".parse().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let mapped_v6: IpAddr = "::ffff:192.0.2.10".parse().unwrap();

        let candidate = Candidate::new("1.1.1.1:40404".parse().unwrap()).unwrap();
        let addr = candidate.custom();
        let route = network
            .register(peer, candidate, url.clone(), Some(bound_ip), None)
            .unwrap();
        assert!(network.is_path_recoverable(&addr, &[bound_ip, loopback]));
        assert!(network.is_path_recoverable(&addr, &[mapped_v6]));
        assert!(network.is_path_recoverable(&addr, &[loopback]));
        assert!(network.is_path_recoverable(&addr, &[]));
        assert!(!network.is_path_recoverable(&addr, &[other_ip, loopback]));
        drop(route);
        assert!(!network.is_path_recoverable(&addr, &[bound_ip, loopback]));

        let proxied = Candidate::new("1.1.1.1:40405".parse().unwrap()).unwrap();
        let proxied_addr = proxied.custom();
        let _proxied_route = network
            .register(peer, proxied, url, Some(loopback), None)
            .unwrap();
        assert!(network.is_path_recoverable(&proxied_addr, &[other_ip]));
    }

    #[test]
    fn pending_probes_accept_delayed_reply_and_expire_after_three_misses() {
        let mut tracker = PendingProbes::new();
        let mut p1 = *b"PTURN1\0aaaaaaaaaaaaaaaa";
        let mut p2 = *b"PTURN1\0bbbbbbbbbbbbbbbb";
        assert!(tracker.record_sent(p1));
        assert!(tracker.record_sent(p2));
        p1[6] = 1;
        assert!(tracker.accept_reply(&p1));
        // Accepting an earlier in-flight reply resets the miss counter.
        assert!(tracker.record_sent(p2));
        p2[6] = 1;
        assert!(tracker.accept_reply(&p2));

        let p3 = *b"PTURN1\0cccccccccccccccc";
        assert!(tracker.record_sent(p3));
        assert!(tracker.record_sent(p3));
        assert!(tracker.record_sent(p3));
        assert!(!tracker.record_sent(p3));
    }
}
