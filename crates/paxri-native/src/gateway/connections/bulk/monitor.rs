//! Passive traffic-share and link-bottleneck monitoring for the primary QUIC connection.
//!
//! Streams on the primary connection update lock-free byte counters as they read and write.
//! A background sampler wakes only while offload-eligible streams are open and evaluates
//! three conditions on each window:
//! 1. Sustained load above a noise floor.
//! 2. High-bandwidth data streams account for the majority of primary traffic.
//! 3. QUIC send telemetry shows the bottleneck is on the network path rather than local
//!    application supply (`app_limited`) or remote peer flow control (`DATA_BLOCKED`).
use iroh::endpoint::{Connection, PathStats};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

pub(super) const MONITOR_INTERVAL: Duration = Duration::from_millis(500);
pub(super) const REQUIRED_STREAK: u8 = 3;
/// Longer streak for receiver-side fallback so a sender with full TX telemetry triggers first.
pub(super) const RX_FALLBACK_STREAK: u8 = 6;
/// Minimum sustained payload and wire throughput before considering an auxiliary link (~2 Mbps).
pub(super) const MIN_LOAD_BYTES_PER_SEC: u64 = 256 * 1024;
/// Minimum per-stream throughput (or cumulative bytes) for a general `priority == 0` stream
/// to count as a high-bandwidth task rather than small sporadic traffic.
pub(super) const HIGH_BW_STREAM_MIN_BYTES_PER_SEC: u64 = 64 * 1024;
pub(super) const HIGH_BW_STREAM_MIN_TOTAL_BYTES: u64 = 256 * 1024;
/// High-bandwidth tasks must represent at least 70% of primary payload bytes.
const HIGH_BW_SHARE_NUM: u128 = 7;
const HIGH_BW_SHARE_DEN: u128 = 10;
/// At least 60% of transmit loop stops must be congestion/pacing limited rather than app-limited.
const SEND_LIMITED_RATIO_NUM: u128 = 6;
const SEND_LIMITED_RATIO_DEN: u128 = 10;
/// Wire throughput at or above 70% of BBRv3's bandwidth estimate indicates link saturation.
const BW_SATURATION_NUM: u128 = 7;
const BW_SATURATION_DEN: u128 = 10;
/// In-flight bytes at or above 70% of cwnd indicates congestion-window saturation.
const CWND_SATURATION_NUM: u128 = 7;
const CWND_SATURATION_DEN: u128 = 10;
/// Minimum queueing delay rise over windowed min-RTT to count as congestion pressure.
const QUEUE_INFLATION_FLOOR: Duration = Duration::from_millis(10);

#[derive(Debug)]
pub(in super::super) struct StreamMeter {
    priority: AtomicI32,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    closed: AtomicBool,
}

impl StreamMeter {
    fn new(priority: i32) -> Self {
        Self {
            priority: AtomicI32::new(priority),
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    pub(in super::super) fn set_priority(&self, priority: i32) {
        self.priority.store(priority, Ordering::Relaxed);
    }

    pub(in super::super) fn record_tx(&self, bytes: usize) {
        if bytes > 0 {
            self.tx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }

    pub(in super::super) fn record_rx(&self, bytes: usize) {
        if bytes > 0 {
            self.rx_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }

    pub(in super::super) fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct TrackedStream {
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
    pub(super) interactive_active: bool,
}

#[derive(Debug, Default)]
pub(super) struct TrafficTracker {
    streams: Mutex<Vec<TrackedStream>>,
    wake: Notify,
}

impl TrafficTracker {
    pub(super) fn register(&self, priority: i32) -> Arc<StreamMeter> {
        let meter = Arc::new(StreamMeter::new(priority));
        self.streams
            .lock()
            .expect("traffic tracker")
            .push(TrackedStream {
                meter: meter.clone(),
                last_tx: 0,
                last_rx: 0,
            });
        if priority <= 0 {
            self.wake.notify_one();
        }
        meter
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
        let mut streams = self.streams.lock().expect("traffic tracker");
        streams.retain(|entry| !entry.meter.closed.load(Ordering::Relaxed));
        streams
            .iter()
            .any(|entry| entry.meter.priority.load(Ordering::Relaxed) <= 0)
    }

    pub(super) fn sample(&self, elapsed: Duration) -> StreamWindow {
        let mut streams = self.streams.lock().expect("traffic tracker");
        let mut window = StreamWindow::default();
        streams.retain_mut(|entry| {
            let tx = entry.meter.tx_bytes.load(Ordering::Relaxed);
            let rx = entry.meter.rx_bytes.load(Ordering::Relaxed);
            let prio = entry.meter.priority.load(Ordering::Relaxed);
            let closed = entry.meter.closed.load(Ordering::Relaxed);

            let d_tx = tx.saturating_sub(entry.last_tx);
            let d_rx = rx.saturating_sub(entry.last_rx);
            entry.last_tx = tx;
            entry.last_rx = rx;

            window.total_tx = window.total_tx.saturating_add(d_tx);
            window.total_rx = window.total_rx.saturating_add(d_rx);

            if prio < 0 {
                window.bulk_tx = window.bulk_tx.saturating_add(d_tx);
                window.bulk_rx = window.bulk_rx.saturating_add(d_rx);
            } else if prio == 0 {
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
            } else if !closed || d_tx > 0 || d_rx > 0 {
                window.interactive_active = true;
            }

            if !closed && prio <= 0 {
                window.has_eligible_open = true;
            }
            !closed
        });
        window
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PathSnapshot {
    pub(super) path_id: u32,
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
    pub(super) fn from_connection(conn: &Connection) -> Option<Self> {
        let paths = conn.paths();
        let path = paths.iter().find(|p| p.is_selected())?;
        let path_id = path.id().to_string().parse::<u32>().ok()?;
        Some(Self::from_stats(path_id, path.stats()))
    }

    fn from_stats(path_id: u32, stats: PathStats) -> Self {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowAssessment {
    pub(super) pressured: bool,
    pub(super) rx_busy: bool,
    pub(super) rx_congested: bool,
    pub(super) tx_goodput_bps: u64,
    pub(super) rx_goodput_bps: u64,
}

pub(super) fn bytes_per_sec(bytes: u64, elapsed: Duration) -> u64 {
    let us = elapsed.as_micros();
    if us == 0 {
        return 0;
    }
    ((u128::from(bytes) * 1_000_000) / us) as u64
}

pub(super) fn evaluate_window(
    prev: &PathSnapshot,
    cur: &PathSnapshot,
    streams: StreamWindow,
    elapsed: Duration,
) -> WindowAssessment {
    if prev.path_id != cur.path_id || elapsed.is_zero() {
        return WindowAssessment {
            pressured: false,
            rx_busy: false,
            rx_congested: false,
            tx_goodput_bps: 0,
            rx_goodput_bps: 0,
        };
    }

    let udp_tx_bps = bytes_per_sec(cur.udp_tx_bytes.saturating_sub(prev.udp_tx_bytes), elapsed);
    let udp_rx_bps = bytes_per_sec(cur.udp_rx_bytes.saturating_sub(prev.udp_rx_bytes), elapsed);
    let stream_tx_bps = bytes_per_sec(streams.total_tx, elapsed);
    let stream_rx_bps = bytes_per_sec(streams.total_rx, elapsed);

    let high_load =
        stream_tx_bps >= MIN_LOAD_BYTES_PER_SEC && udp_tx_bps >= MIN_LOAD_BYTES_PER_SEC;
    let high_bw_dominant = streams.total_tx > 0
        && u128::from(streams.bulk_tx) * HIGH_BW_SHARE_DEN
            >= u128::from(streams.total_tx) * HIGH_BW_SHARE_NUM;

    let d_cwnd_lim = cur.cwnd_limited_events.saturating_sub(prev.cwnd_limited_events);
    let d_pacing_lim = cur.pacing_limited_events.saturating_sub(prev.pacing_limited_events);
    let d_send_lim = d_cwnd_lim.saturating_add(d_pacing_lim);
    let d_app_lim = cur.app_limited_events.saturating_sub(prev.app_limited_events);
    let d_flow_blocked = cur
        .data_blocked
        .saturating_sub(prev.data_blocked)
        .saturating_add(cur.stream_data_blocked.saturating_sub(prev.stream_data_blocked));
    let d_sent_pkts = cur.sent_packets.saturating_sub(prev.sent_packets);
    let d_lost_pkts = cur.lost_packets.saturating_sub(prev.lost_packets);
    let d_congestion = cur.congestion_events.saturating_sub(prev.congestion_events);

    let total_stops = d_send_lim.saturating_add(d_app_lim);
    let not_app_limited = d_send_lim > 0
        && u128::from(d_send_lim) * SEND_LIMITED_RATIO_DEN
            >= u128::from(total_stops) * SEND_LIMITED_RATIO_NUM;
    let peer_flow_limited = d_flow_blocked > 0
        && u128::from(d_flow_blocked) * 4 >= u128::from(d_send_lim)
        && u128::from(cur.bytes_in_flight) * 2 < u128::from(cur.cwnd.max(1));

    let bw_saturated = cur.bandwidth_estimate_bps.is_some_and(|bw_bits| {
        bw_bits > 0
            && u128::from(udp_tx_bps) * 8 * BW_SATURATION_DEN
                >= u128::from(bw_bits) * BW_SATURATION_NUM
    });
    let cwnd_saturated = d_cwnd_lim > 0
        || (cur.cwnd > 0
            && u128::from(cur.bytes_in_flight) * CWND_SATURATION_DEN
                >= u128::from(cur.cwnd) * CWND_SATURATION_NUM);
    let queue_inflated = !cur.min_rtt.is_zero()
        && cur.rtt >= cur.min_rtt.saturating_add((cur.min_rtt / 4).max(QUEUE_INFLATION_FLOOR));
    let loss_pressure = d_congestion > 0
        || (d_sent_pkts >= 20 && u128::from(d_lost_pkts) * 100 >= u128::from(d_sent_pkts));

    let link_bottlenecked = not_app_limited
        && !peer_flow_limited
        && (bw_saturated || cwnd_saturated || queue_inflated || loss_pressure);

    // Approximate application goodput from wire bytes (~5% QUIC/UDP overhead) to avoid
    // initial stream-buffer fill spikes inflating the primary baseline.
    let wire_goodput = udp_tx_bps.saturating_mul(95) / 100;
    let bbr_goodput = cur
        .bandwidth_estimate_bps
        .map(|bits| (bits / 8).saturating_mul(90) / 100)
        .unwrap_or(0)
        .min(udp_tx_bps.saturating_mul(2));
    let tx_goodput_bps = wire_goodput.max(bbr_goodput);

    let rx_busy = stream_rx_bps >= MIN_LOAD_BYTES_PER_SEC
        && udp_rx_bps >= MIN_LOAD_BYTES_PER_SEC
        && streams.total_rx > 0
        && u128::from(streams.bulk_rx) * HIGH_BW_SHARE_DEN
            >= u128::from(streams.total_rx) * HIGH_BW_SHARE_NUM;
    let rx_goodput_bps = udp_rx_bps.saturating_mul(95) / 100;

    WindowAssessment {
        pressured: high_load && high_bw_dominant && link_bottlenecked,
        rx_busy,
        rx_congested: rx_busy && queue_inflated,
        tx_goodput_bps,
        rx_goodput_bps,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TriggerDirection {
    Tx,
    Rx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TriggerSignal {
    pub(super) direction: TriggerDirection,
    pub(super) tx_goodput_bps: Option<u64>,
    pub(super) rx_goodput_bps: Option<u64>,
    pub(super) interactive: bool,
}

#[derive(Debug, Default)]
pub(super) struct PressureTracker {
    streak: u8,
    tx_sum: u128,
    rx_sum: u128,
    rx_busy_ticks: u8,
    rx_only_streak: u8,
    rx_only_sum: u128,
    interactive_seen: bool,
}

impl PressureTracker {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn observe(
        &mut self,
        assessment: WindowAssessment,
        interactive: bool,
        allow_rx_fallback: bool,
    ) -> Option<TriggerSignal> {
        if assessment.pressured {
            self.rx_only_streak = 0;
            self.rx_only_sum = 0;
            self.streak = self.streak.saturating_add(1);
            self.tx_sum = self.tx_sum.saturating_add(u128::from(assessment.tx_goodput_bps));
            if assessment.rx_busy {
                self.rx_sum = self.rx_sum.saturating_add(u128::from(assessment.rx_goodput_bps));
                self.rx_busy_ticks = self.rx_busy_ticks.saturating_add(1);
            }
            self.interactive_seen |= interactive;

            if self.streak < REQUIRED_STREAK {
                return None;
            }
            let ticks = u128::from(self.streak);
            let signal = TriggerSignal {
                direction: TriggerDirection::Tx,
                tx_goodput_bps: Some((self.tx_sum / ticks) as u64),
                rx_goodput_bps: (self.rx_busy_ticks >= REQUIRED_STREAK / 2 + 1)
                    .then(|| (self.rx_sum / u128::from(self.rx_busy_ticks)) as u64),
                interactive: self.interactive_seen,
            };
            self.reset();
            return Some(signal);
        }

        self.streak = 0;
        self.tx_sum = 0;
        self.rx_sum = 0;
        self.rx_busy_ticks = 0;

        if allow_rx_fallback && assessment.rx_congested {
            self.rx_only_streak = self.rx_only_streak.saturating_add(1);
            self.rx_only_sum = self
                .rx_only_sum
                .saturating_add(u128::from(assessment.rx_goodput_bps));
            self.interactive_seen |= interactive;
            if self.rx_only_streak >= RX_FALLBACK_STREAK {
                let signal = TriggerSignal {
                    direction: TriggerDirection::Rx,
                    tx_goodput_bps: None,
                    rx_goodput_bps: Some((self.rx_only_sum / u128::from(self.rx_only_streak)) as u64),
                    interactive: self.interactive_seen,
                };
                self.reset();
                return Some(signal);
            }
        } else {
            self.rx_only_streak = 0;
            self.rx_only_sum = 0;
            self.interactive_seen = false;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saturated_snapshots() -> (PathSnapshot, PathSnapshot) {
        let prev = PathSnapshot {
            path_id: 0,
            udp_tx_bytes: 1_000_000,
            udp_rx_bytes: 50_000,
            sent_packets: 1_000,
            lost_packets: 0,
            congestion_events: 0,
            cwnd_limited_events: 10,
            pacing_limited_events: 100,
            app_limited_events: 5,
            data_blocked: 0,
            stream_data_blocked: 0,
            cwnd: 64 * 1024,
            bytes_in_flight: 50 * 1024,
            bandwidth_estimate_bps: Some(20_000_000),
            rtt: Duration::from_millis(12),
            min_rtt: Duration::from_millis(10),
        };
        let cur = PathSnapshot {
            // 1.25 MB in 500 ms = 2.5 MB/s = 20 Mbps.
            udp_tx_bytes: prev.udp_tx_bytes + 1_250_000,
            udp_rx_bytes: prev.udp_rx_bytes + 5_000,
            sent_packets: prev.sent_packets + 1_000,
            cwnd_limited_events: prev.cwnd_limited_events + 20,
            pacing_limited_events: prev.pacing_limited_events + 120,
            app_limited_events: prev.app_limited_events + 2,
            ..prev
        };
        (prev, cur)
    }

    #[test]
    fn requires_high_load_high_bandwidth_share_and_link_bottleneck() {
        let (prev, cur) = saturated_snapshots();
        let bulk_streams = StreamWindow {
            total_tx: 1_200_000,
            bulk_tx: 1_150_000,
            has_eligible_open: true,
            ..Default::default()
        };
        let ok = evaluate_window(&prev, &cur, bulk_streams, MONITOR_INTERVAL);
        assert!(ok.pressured);
        assert!(!ok.rx_busy);
        assert!(ok.tx_goodput_bps >= 2_200_000);

        // Low load does not trigger even when link counters move.
        let low_load = PathSnapshot {
            udp_tx_bytes: prev.udp_tx_bytes + 32 * 1024,
            ..cur
        };
        let low_streams = StreamWindow {
            total_tx: 32 * 1024,
            bulk_tx: 32 * 1024,
            has_eligible_open: true,
            ..Default::default()
        };
        assert!(!evaluate_window(&prev, &low_load, low_streams, MONITOR_INTERVAL).pressured);

        // High load dominated by high-priority interactive traffic does not trigger.
        let interactive_streams = StreamWindow {
            total_tx: 1_200_000,
            bulk_tx: 200_000, // 16.7% < 70%
            has_eligible_open: true,
            interactive_active: true,
            ..Default::default()
        };
        assert!(!evaluate_window(&prev, &cur, interactive_streams, MONITOR_INTERVAL).pressured);

        // Local disk/CPU bottleneck: app_limited dominates and bandwidth is underutilized.
        let app_limited = PathSnapshot {
            udp_tx_bytes: prev.udp_tx_bytes + 500_000,
            cwnd_limited_events: prev.cwnd_limited_events,
            pacing_limited_events: prev.pacing_limited_events + 4,
            app_limited_events: prev.app_limited_events + 80,
            bytes_in_flight: 8 * 1024,
            bandwidth_estimate_bps: Some(100_000_000),
            ..prev
        };
        assert!(!evaluate_window(&prev, &app_limited, bulk_streams, MONITOR_INTERVAL).pressured);

        // Remote slow consumer: peer flow control blocks sender while cwnd is underutilized.
        let peer_blocked = PathSnapshot {
            stream_data_blocked: prev.stream_data_blocked + 40,
            cwnd_limited_events: prev.cwnd_limited_events,
            pacing_limited_events: prev.pacing_limited_events + 50,
            bytes_in_flight: 10 * 1024,
            ..cur
        };
        assert!(!evaluate_window(&prev, &peer_blocked, bulk_streams, MONITOR_INTERVAL).pressured);

        // Path migration resets comparison instead of mixing counters from two paths.
        let migrated = PathSnapshot { path_id: 1, ..cur };
        assert!(!evaluate_window(&prev, &migrated, bulk_streams, MONITOR_INTERVAL).pressured);
    }

    #[test]
    fn pressure_tracker_requires_consecutive_windows_and_averages_baseline() {
        let mut tracker = PressureTracker::default();
        let pressured = |bps| WindowAssessment {
            pressured: true,
            rx_busy: false,
            rx_congested: false,
            tx_goodput_bps: bps,
            rx_goodput_bps: 0,
        };
        let idle = WindowAssessment {
            pressured: false,
            rx_busy: false,
            rx_congested: false,
            tx_goodput_bps: 0,
            rx_goodput_bps: 0,
        };
        assert!(tracker.observe(pressured(2_000_000), false, false).is_none());
        assert!(tracker.observe(pressured(2_200_000), false, false).is_none());
        // An idle gap resets the streak.
        assert!(tracker.observe(idle, false, false).is_none());
        assert!(tracker.observe(pressured(2_000_000), false, false).is_none());
        assert!(tracker.observe(pressured(2_400_000), true, false).is_none());
        let trigger = tracker
            .observe(pressured(2_200_000), false, false)
            .expect("third consecutive window triggers");
        assert_eq!(trigger.direction, TriggerDirection::Tx);
        assert_eq!(trigger.tx_goodput_bps, Some(2_200_000));
        assert_eq!(trigger.rx_goodput_bps, None);
        assert!(trigger.interactive);
        // Streak resets after emitting a trigger.
        assert!(tracker.observe(pressured(2_200_000), false, false).is_none());

        // Receiver-side fallback triggers after 6 congested windows when multi-NIC is enabled
        // (for example Android downloading over saturated Wi-Fi with sleeping cellular).
        let rx_congested = WindowAssessment {
            pressured: false,
            rx_busy: true,
            rx_congested: true,
            tx_goodput_bps: 0,
            rx_goodput_bps: 1_800_000,
        };
        tracker.reset();
        for _ in 0..(RX_FALLBACK_STREAK - 1) {
            assert!(tracker.observe(rx_congested, false, true).is_none());
        }
        let rx_trigger = tracker
            .observe(rx_congested, false, true)
            .expect("sixth congested RX window triggers multi-NIC fallback");
        assert_eq!(rx_trigger.direction, TriggerDirection::Rx);
        assert_eq!(rx_trigger.tx_goodput_bps, None);
        assert_eq!(rx_trigger.rx_goodput_bps, Some(1_800_000));
    }

    #[test]
    fn traffic_tracker_classifies_streams_by_priority_and_prunes_closed() {
        let tracker = TrafficTracker::default();
        let term = tracker.register(1);
        let forward = tracker.register(0);
        let file = tracker.register(-1);

        term.record_tx(100_000);
        forward.record_tx(200_000); // 400 KiB/s in 500ms -> high-bw
        file.record_tx(300_000);
        file.close();

        let window = tracker.sample(MONITOR_INTERVAL);
        assert_eq!(window.total_tx, 600_000);
        assert_eq!(window.bulk_tx, 500_000);
        assert!(window.has_eligible_open); // forward is still open
        assert!(window.interactive_active);

        // After closing forward, no eligible streams remain open.
        forward.close();
        let next = tracker.sample(MONITOR_INTERVAL);
        assert_eq!(next.total_tx, 0);
        assert!(!next.has_eligible_open);
        assert!(next.interactive_active);
    }
}
