//! Shared passive connection and network topology telemetry.
mod topology;
use paxri_core::session::priority;
pub(crate) use topology::{NetworkTelemetry, NetworkWatch, OsInterface};
pub(super) use topology::TopologyReport;
use iroh::{
    TransportAddr,
    endpoint::{Connection, LocalTransportAddr, Path, PathId, PathStats},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{sync::{Notify, watch}, time::Instant};

pub(super) const MONITOR_INTERVAL: Duration = Duration::from_millis(500);
/// Minimum per-stream throughput (or cumulative bytes) for a general `priority == 0` stream
/// to count as a high-bandwidth task rather than small sporadic traffic.
pub(super) const HIGH_BW_STREAM_MIN_BYTES_PER_SEC: u64 = 64 * 1024;
pub(super) const HIGH_BW_STREAM_MIN_TOTAL_BYTES: u64 = 256 * 1024;

#[derive(Debug)]
pub(super) struct StreamMeter {
    priority: AtomicI32,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    write_pending: AtomicBool,
}

impl StreamMeter {
    fn new(priority: i32) -> Self {
        Self {
            priority: AtomicI32::new(priority),
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            write_pending: AtomicBool::new(false),
        }
    }

    pub(super) fn set_priority(&self, priority: i32) {
        self.priority.store(priority, Ordering::Relaxed);
    }

    pub(super) fn record_tx(&self, bytes: usize) {
        if bytes > 0 {
            self.tx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }

    pub(super) fn record_rx(&self, bytes: usize) {
        if bytes > 0 {
            self.rx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }

    /// Keep stalled business writes visible after QUIC's blocked-frame counters stop advancing.
    pub(super) fn set_write_pending(&self, pending: bool) {
        self.write_pending.store(pending, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct TrackedStream {
    closed: bool,
    meter: Arc<StreamMeter>,
    last_tx: u64,
    last_rx: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct StreamWindow {
    pub(super) total_tx: u64,
    pub(super) bulk_tx: u64,
    pub(super) total_rx: u64,
    pub(super) bulk_rx: u64,
    pub(super) has_eligible_open: bool,
    pub(super) tx_backpressured: bool,
}

#[derive(Debug, Default)]
struct TrackedStreams {
    sampling: bool,
    // Each entry owns its Arc, so its address is unique until removal.
    entries: HashMap<usize, TrackedStream>,
}

#[derive(Debug, Default)]
pub(super) struct TrafficTracker {
    streams: Mutex<TrackedStreams>,
    wake: Notify,
}

impl TrafficTracker {
    pub(super) fn register(&self, priority: i32) -> Arc<StreamMeter> {
        let meter = Arc::new(StreamMeter::new(priority));
        self.streams.lock().expect("traffic tracker").entries.insert(
            Arc::as_ptr(&meter) as usize,
            TrackedStream { meter: meter.clone(), last_tx: 0, last_rx: 0, closed: false },
        );
        if priority <= priority::NORMAL {
            self.wake.notify_one();
        }
        meter
    }

    pub(super) fn close(&self, meter: &Arc<StreamMeter>) {
        let id = Arc::as_ptr(meter) as usize;
        let mut streams = self.streams.lock().expect("traffic tracker");
        if streams.sampling {
            // Count the final bytes in the active window before releasing the entry.
            streams.entries.get_mut(&id).expect("registered stream").closed = true;
        } else {
            streams.entries.remove(&id);
        }
    }

    pub(super) fn wake(&self) {
        self.wake.notify_one();
    }

    pub(super) async fn wait_for_eligible(&self) {
        loop {
            let notified = self.wake.notified();
            if self.has_eligible_open() {
                return;
            }
            notified.await;
        }
    }

    fn has_eligible_open(&self) -> bool {
        self.streams.lock().expect("traffic tracker").entries.values()
            .any(|entry| !entry.closed && entry.meter.priority.load(Ordering::Relaxed) <= priority::NORMAL)
    }

    pub(super) fn start_sampling(&self) {
        let mut streams = self.streams.lock().expect("traffic tracker");
        streams.sampling = true;
        // Bytes from before the monitor woke do not belong to its first window.
        for entry in streams.entries.values_mut() {
            entry.last_tx = entry.meter.tx_bytes.load(Ordering::Relaxed);
            entry.last_rx = entry.meter.rx_bytes.load(Ordering::Relaxed);
        }
    }

    pub(super) fn sample(&self, elapsed: Duration) -> StreamWindow {
        let mut streams = self.streams.lock().expect("traffic tracker");
        let mut window = StreamWindow::default();
        streams.entries.retain(|_, entry| {
            let tx = entry.meter.tx_bytes.load(Ordering::Relaxed);
            let rx = entry.meter.rx_bytes.load(Ordering::Relaxed);
            let prio = entry.meter.priority.load(Ordering::Relaxed);
            let closed = entry.closed;

            let d_tx = tx.saturating_sub(entry.last_tx);
            let d_rx = rx.saturating_sub(entry.last_rx);
            entry.last_tx = tx;
            entry.last_rx = rx;

            window.total_tx = window.total_tx.saturating_add(d_tx);
            window.total_rx = window.total_rx.saturating_add(d_rx);

            if prio < priority::NORMAL {
                window.bulk_tx = window.bulk_tx.saturating_add(d_tx);
                window.bulk_rx = window.bulk_rx.saturating_add(d_rx);
            } else if prio == priority::NORMAL {
                if d_tx > 0
                    && (tx >= HIGH_BW_STREAM_MIN_TOTAL_BYTES
                        || bytes_per_sec(d_tx, elapsed) >= HIGH_BW_STREAM_MIN_BYTES_PER_SEC)
                {
                    window.bulk_tx = window.bulk_tx.saturating_add(d_tx);
                }
                if d_rx > 0
                    && (rx >= HIGH_BW_STREAM_MIN_TOTAL_BYTES
                        || bytes_per_sec(d_rx, elapsed) >= HIGH_BW_STREAM_MIN_BYTES_PER_SEC)
                {
                    window.bulk_rx = window.bulk_rx.saturating_add(d_rx);
                }
            }

            if !closed && prio <= priority::NORMAL {
                window.has_eligible_open = true;
                window.tx_backpressured |= entry.meter.write_pending.load(Ordering::Relaxed);
            }
            !closed
        });
        window
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PathSnapshot {
    pub(super) path_id: PathId,
    pub(super) udp_tx_bytes: u64,
    pub(super) udp_rx_bytes: u64,
    pub(super) sent_packets: u64,
    pub(super) lost_packets: u64,
    pub(super) congestion_events: u64,
    pub(super) cwnd_limited_events: u64,
    pub(super) pacing_limited_events: u64,
    pub(super) app_limited_events: u64,
    pub(super) data_blocked: u64,
    pub(super) stream_data_blocked: u64,
    pub(super) cwnd: u64,
    pub(super) bytes_in_flight: u64,
    pub(super) bandwidth_estimate_bps: Option<u64>,
    pub(super) rtt: Duration,
    pub(super) min_rtt: Duration,
}

impl PathSnapshot {
    fn from_stats(path_id: PathId, stats: PathStats) -> Self {
        Self {
            path_id,
            udp_tx_bytes: stats.udp_tx.bytes,
            udp_rx_bytes: stats.udp_rx.bytes,
            sent_packets: stats.sent_packets,
            lost_packets: stats.lost_packets,
            congestion_events: stats.congestion_events,
            cwnd_limited_events: stats.cwnd_limited_events,
            pacing_limited_events: stats.pacing_limited_events,
            app_limited_events: stats.app_limited_events,
            data_blocked: stats.frame_tx.data_blocked,
            stream_data_blocked: stats.frame_tx.stream_data_blocked,
            cwnd: stats.cwnd,
            bytes_in_flight: stats.bytes_in_flight,
            bandwidth_estimate_bps: stats.bandwidth_estimate,
            rtt: stats.rtt,
            min_rtt: stats.min_rtt,
        }
    }
}

pub(super) fn bytes_per_sec(bytes: u64, elapsed: Duration) -> u64 {
    let us = elapsed.as_micros();
    if us == 0 {
        return 0;
    }
    ((u128::from(bytes) * 1_000_000) / us) as u64
}

/// Reuse an observation for one monitor window. Decisions that require new ACKs
/// request fresh readings explicitly. Topology and selection always come from
/// a current PathList, never from the cache.
pub(super) const SNAPSHOT_MAX_AGE: Duration = MONITOR_INTERVAL;

#[derive(Clone, Copy, Debug)]
struct CachedPath {
    at: Instant,
    selected: bool,
    stats: PathStats,
}

#[derive(Debug)]
pub(super) struct PathReading {
    pub(super) id: PathId,
    pub(super) remote: TransportAddr,
    pub(super) local: LocalTransportAddr,
    pub(super) selected: bool,
    pub(super) stats: PathStats,
}

impl PathReading {
    fn new(path: &Path<'_>, stats: PathStats) -> Self {
        Self {
            id: path.id(),
            remote: path.remote_addr().clone(),
            local: path.local_addr().clone(),
            selected: path.is_selected(),
            stats,
        }
    }
}

/// One instance per physical QUIC connection. Counters are registered only when
/// multi-interface scheduling is enabled. Reading RTT/status never starts a timer.
#[derive(Debug, Default)]
pub(super) struct ConnectionTelemetry {
    pub(super) traffic: TrafficTracker,
    paths: Mutex<BTreeMap<PathId, CachedPath>>,
    pub(super) peer_topology: watch::Sender<Option<TopologyReport>>,
}

impl ConnectionTelemetry {
    fn read(
        cache: &mut BTreeMap<PathId, CachedPath>,
        path: &Path<'_>,
        max_age: Duration,
    ) -> PathStats {
        let now = Instant::now();
        if !max_age.is_zero()
            && let Some(sample) = cache.get(&path.id())
            && sample.selected == path.is_selected()
            && now.saturating_duration_since(sample.at) <= max_age
        {
            return sample.stats;
        }
        let stats = path.stats();
        cache.insert(
            path.id(),
            CachedPath {
                at: now,
                selected: path.is_selected(),
                stats,
            },
        );
        stats
    }

    /// Read the current path list once; each path's statistics are read at most
    /// once in this observation. A zero max_age bypasses the cache.
    pub(super) fn paths(&self, conn: &Connection, max_age: Duration) -> Vec<PathReading> {
        let mut cache = self.paths.lock().expect("connection telemetry");
        let paths = conn.paths();
        cache.retain(|id, _| paths.get(*id).is_some());
        paths
            .iter()
            .map(|path| {
                let stats = Self::read(&mut cache, &path, max_age);
                PathReading::new(&path, stats)
            })
            .collect()
    }

    /// Path-selection events require current measurements, not old cached RTTs.
    pub(super) fn path_rtt(&self, conn: &Connection, id: PathId) -> Option<Duration> {
        let mut cache = self.paths.lock().expect("connection telemetry");
        let paths = conn.paths();
        cache.retain(|id, _| paths.get(*id).is_some());
        let path = paths.get(id)?;
        Some(Self::read(&mut cache, &path, Duration::ZERO).rtt)
    }

    fn selected(&self, conn: &Connection) -> Option<PathSnapshot> {
        let mut cache = self.paths.lock().expect("connection telemetry");
        let paths = conn.paths();
        cache.retain(|id, _| paths.get(*id).is_some());
        let path = paths.iter().find(|path| path.is_selected())?;
        Some(PathSnapshot::from_stats(
            path.id(),
            Self::read(&mut cache, &path, Duration::ZERO),
        ))
    }

    /// Connection totals include retired paths, unlike a sum of open-path readings.
    pub(super) fn wire_bytes(&self, conn: &Connection) -> (u64, u64) {
        let stats = conn.stats();
        (stats.udp_tx.bytes, stats.udp_rx.bytes)
    }
}

/// The path selector reads live statistics in its synchronous QUIC callback;
/// it must not wait for the business monitor or use a cached sample.
#[derive(Clone, Copy, Debug)]
pub(super) struct RttSample {
    pub(super) acks: u64,
    pub(super) rtt: Duration,
}

impl RttSample {
    pub(super) fn from_stats(stats: &PathStats) -> Self {
        Self {
            acks: stats.frame_rx.acks.saturating_add(stats.frame_rx.path_acks),
            rtt: stats.rtt,
        }
    }

    pub(super) fn fresh(self, old: Self) -> bool {
        self.acks > old.acks || self.rtt != old.rtt
    }
}

/// Both main and auxiliary monitor loops use the same sampling cursor. The
/// caller owns the timer, so inactive/disabled connections need no extra task.
pub(super) struct Sampler<'a> {
    telemetry: &'a ConnectionTelemetry,
    previous: Option<PathSnapshot>,
    last: Instant,
}

pub(super) struct LoadWindow {
    pub(super) at: Instant,
    pub(super) elapsed: Duration,
    pub(super) streams: StreamWindow,
    pub(super) paths: Option<(PathSnapshot, PathSnapshot)>,
}

impl Drop for Sampler<'_> {
    fn drop(&mut self) {
        let mut streams = self.telemetry.traffic.streams.lock().expect("traffic tracker");
        streams.sampling = false;
        streams.entries.retain(|_, entry| !entry.closed);
    }
}

impl<'a> Sampler<'a> {
    pub(super) fn new(telemetry: &'a ConnectionTelemetry, conn: &Connection) -> Self {
        telemetry.traffic.start_sampling();
        Self {
            telemetry,
            previous: telemetry.selected(conn),
            last: Instant::now(),
        }
    }

    pub(super) fn sample(&mut self, conn: &Connection) -> LoadWindow {
        let at = Instant::now();
        let elapsed = at.saturating_duration_since(self.last);
        self.last = at;
        let streams = self.telemetry.traffic.sample(elapsed);
        let current = self.telemetry.selected(conn);
        let paths = self
            .previous
            .zip(current)
            .filter(|(prev, cur)| prev.path_id == cur.path_id && !elapsed.is_zero());
        self.previous = current;
        LoadWindow {
            at,
            elapsed,
            streams,
            paths,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use iroh::{
        Endpoint, RelayMode,
        endpoint::{PortmapperConfig, presets},
    };
    use std::net::Ipv4Addr;
    use tokio::time::timeout;

    async fn pair() -> Result<(Endpoint, Endpoint, Connection, Connection)> {
        async fn endpoint() -> Result<Endpoint> {
            Ok(Endpoint::builder(presets::Minimal)
                .bind_addr((Ipv4Addr::LOCALHOST, 0))?
                .relay_mode(RelayMode::Disabled)
                .portmapper_config(PortmapperConfig::Disabled)
                .bind()
                .await?)
        }
        let (a, b) = tokio::try_join!(endpoint(), endpoint())?;
        let alpn = b"paxri/telemetry/test";
        b.set_alpns(vec![alpn.to_vec()]);
        let (conn, peer) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                async { Ok::<_, anyhow::Error>(a.connect(b.addr(), alpn).await?) },
                async {
                    Ok::<_, anyhow::Error>(b.accept().await.context("endpoint closed")?.await?)
                },
            )
        })
        .await??;
        Ok((a, b, conn, peer))
    }

    #[tokio::test]
    async fn shared_paths_reuse_only_fresh_matching_observations() -> Result<()> {
        let (a, b, conn, _peer) = pair().await?;
        let telemetry = ConnectionTelemetry::default();
        let baseline = telemetry.paths(&conn, Duration::ZERO);
        let selected = baseline
            .iter()
            .find(|p| p.selected)
            .context("selected path")?;
        let id = selected.id;
        let mut synthetic = selected.stats;
        synthetic.rtt = Duration::from_secs(12345);
        let insert = |age: Duration, selected: bool| {
            telemetry.paths.lock().unwrap().insert(
                id,
                CachedPath {
                    at: Instant::now() - age,
                    selected,
                    stats: synthetic,
                },
            );
        };
        let rtt = |age| {
            telemetry
                .paths(&conn, age)
                .iter()
                .find(|p| p.id == id)
                .unwrap()
                .stats
                .rtt
        };

        insert(Duration::ZERO, true);
        assert_eq!(rtt(SNAPSHOT_MAX_AGE), synthetic.rtt);
        assert_ne!(
            rtt(Duration::ZERO),
            synthetic.rtt,
            "confirmation must bypass cached stats"
        );

        insert(SNAPSHOT_MAX_AGE + Duration::from_millis(1), true);
        assert_ne!(rtt(SNAPSHOT_MAX_AGE), synthetic.rtt, "expired observation");
        insert(Duration::ZERO, false);
        assert_ne!(
            rtt(SNAPSHOT_MAX_AGE),
            synthetic.rtt,
            "path changed selection role"
        );
        insert(Duration::ZERO, true);
        assert_ne!(
            telemetry.path_rtt(&conn, id),
            Some(synthetic.rtt),
            "route events need live RTT"
        );

        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn closed_streams_are_retained_only_for_an_active_sample() -> Result<()> {
        let (a, b, conn, _peer) = pair().await?;
        let telemetry = ConnectionTelemetry::default();
        let tracker = &telemetry.traffic;
        for _ in 0..512 {
            tracker.close(&tracker.register(0));
        }
        assert!(tracker.streams.lock().unwrap().entries.is_empty());
        let open = tracker.register(-1);
        open.record_tx(17);
        let mut sampler = Sampler::new(&telemetry, &conn);
        open.record_tx(23);
        tracker.close(&open);
        assert_eq!(sampler.sample(&conn).streams.bulk_tx, 23);
        assert!(tracker.streams.lock().unwrap().entries.is_empty());
        tracker.close(&tracker.register(0));
        drop(sampler);
        assert!(tracker.streams.lock().unwrap().entries.is_empty());
        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn diagnostics_do_not_consume_load_window_and_migration_resets_baseline() -> Result<()> {
        let (a, b, conn, _peer) = pair().await?;
        let telemetry = ConnectionTelemetry::default();
        let meter = telemetry.traffic.register(-1);
        let mut sampler = Sampler::new(&telemetry, &conn);
        meter.record_tx(128 * 1024);
        meter.record_rx(32 * 1024);
        // Multiple readers can inspect path metrics without consuming application bytes.
        let _ = telemetry.paths(&conn, SNAPSHOT_MAX_AGE);
        let _ = telemetry.wire_bytes(&conn);
        let _ = telemetry.paths(&conn, Duration::ZERO);
        let first = sampler.sample(&conn);
        assert!(first.paths.is_some());
        assert_eq!(first.streams.total_tx, 128 * 1024);
        assert_eq!(first.streams.total_rx, 32 * 1024);
        let next = sampler.sample(&conn);
        assert_eq!(next.streams.total_tx, 0);
        assert_eq!(next.streams.total_rx, 0);

        // Simulate a previous sample from another path. Counter deltas spanning
        // different paths are invalid, but the following window uses the new baseline.
        sampler.previous.as_mut().unwrap().path_id = PathId::MAX;
        assert!(sampler.sample(&conn).paths.is_none());
        assert!(sampler.sample(&conn).paths.is_some());

        a.close().await;
        b.close().await;
        Ok(())
    }
}
