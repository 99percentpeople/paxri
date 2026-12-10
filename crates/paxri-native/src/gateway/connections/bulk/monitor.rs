//! Passive traffic-share and link-bottleneck monitoring for each QUIC connection.
//!
//! Streams on the primary connection update lock-free byte counters as they read and write.
//! A background sampler wakes only while offload-eligible streams are open and evaluates
//! three conditions on each window:
//! 1. Sustained load above a noise floor.
//! 2. High-bandwidth data streams account for the majority of primary traffic.
//! 3. QUIC send telemetry shows the bottleneck is on the network path rather than local
//!    application supply (`app_limited`) or remote peer flow control (`DATA_BLOCKED`).
#[cfg(test)]
use crate::gateway::telemetry::{MONITOR_INTERVAL, TrafficTracker};
use crate::gateway::telemetry::{PathSnapshot, StreamWindow, bytes_per_sec};
use iroh::endpoint::PathId;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub(super) const REQUIRED_STREAK: u8 = 3;
/// Longer streak for receiver-side fallback so a sender with full TX telemetry triggers first.
pub(super) const RX_FALLBACK_STREAK: u8 = 6;
/// Minimum sustained payload and wire throughput before considering an auxiliary link (~2 Mbps).
pub(super) const MIN_LOAD_BYTES_PER_SEC: u64 = 256 * 1024;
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
/// Consecutive unpressured windows required before clearing directional overflow pressure.
pub(super) const PRESSURE_HOLD_WINDOWS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WindowAssessment {
    pub(super) pressured: bool,
    pub(super) rx_busy: bool,
    pub(super) rx_congested: bool,
    pub(super) tx_goodput_bps: u64,
    pub(super) rx_goodput_bps: u64,
}

#[cfg(test)]
pub(super) fn evaluate_window(
    prev: &PathSnapshot,
    cur: &PathSnapshot,
    streams: StreamWindow,
    elapsed: Duration,
) -> WindowAssessment {
    evaluate_window_with_baseline(prev, cur, streams, elapsed, None)
}

pub(super) fn evaluate_window_with_baseline(
    prev: &PathSnapshot,
    cur: &PathSnapshot,
    streams: StreamWindow,
    elapsed: Duration,
    rx_baseline_rtt: Option<Duration>,
) -> WindowAssessment {
    evaluate_window_for(
        prev,
        cur,
        streams,
        elapsed,
        rx_baseline_rtt,
        WindowPurpose::PrimarySetup,
    )
}

/// Existing auxiliary capacity must stop accepting work even when a slow link
/// cannot reach the primary setup noise floor. Flow control also occupies it.
pub(super) fn evaluate_auxiliary_window(
    prev: &PathSnapshot,
    cur: &PathSnapshot,
    streams: StreamWindow,
    elapsed: Duration,
    rx_baseline_rtt: Option<Duration>,
) -> WindowAssessment {
    evaluate_window_for(
        prev,
        cur,
        streams,
        elapsed,
        rx_baseline_rtt,
        WindowPurpose::AuxiliaryAdmission,
    )
}

enum WindowPurpose {
    PrimarySetup,
    AuxiliaryAdmission,
}

fn evaluate_window_for(
    prev: &PathSnapshot,
    cur: &PathSnapshot,
    streams: StreamWindow,
    elapsed: Duration,
    rx_baseline_rtt: Option<Duration>,
    purpose: WindowPurpose,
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

    let high_load = stream_tx_bps >= MIN_LOAD_BYTES_PER_SEC && udp_tx_bps >= MIN_LOAD_BYTES_PER_SEC;
    let high_bw_dominant = streams.total_tx > 0
        && u128::from(streams.bulk_tx) * HIGH_BW_SHARE_DEN
            >= u128::from(streams.total_tx) * HIGH_BW_SHARE_NUM;

    let d_cwnd_lim = cur
        .cwnd_limited_events
        .saturating_sub(prev.cwnd_limited_events);
    let d_pacing_lim = cur
        .pacing_limited_events
        .saturating_sub(prev.pacing_limited_events);
    let d_send_lim = d_cwnd_lim.saturating_add(d_pacing_lim);
    let d_app_lim = cur
        .app_limited_events
        .saturating_sub(prev.app_limited_events);
    let d_flow_blocked = cur
        .data_blocked
        .saturating_sub(prev.data_blocked)
        .saturating_add(
            cur.stream_data_blocked
                .saturating_sub(prev.stream_data_blocked),
        );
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
        && cur.rtt
            >= cur
                .min_rtt
                .saturating_add((cur.min_rtt / 4).max(QUEUE_INFLATION_FLOOR));
    let effective_rx_min = match (cur.min_rtt.is_zero(), rx_baseline_rtt) {
        (true, Some(base)) if !base.is_zero() => base,
        (false, Some(base)) if !base.is_zero() => cur.min_rtt.min(base),
        (false, _) => cur.min_rtt,
        (true, _) => Duration::ZERO,
    };
    let rx_queue_inflated = !effective_rx_min.is_zero()
        && cur.rtt
            >= effective_rx_min.saturating_add((effective_rx_min / 4).max(QUEUE_INFLATION_FLOOR));
    let loss_pressure = d_congestion > 0
        || (d_sent_pkts >= 20 && u128::from(d_lost_pkts) * 100 >= u128::from(d_sent_pkts));

    let link_bottlenecked = not_app_limited
        && !peer_flow_limited
        && (bw_saturated || cwnd_saturated || queue_inflated || loss_pressure);

    // Approximate application goodput from wire bytes (~5% QUIC/UDP overhead) to avoid
    // initial stream-buffer fill spikes inflating observed load.
    let wire_goodput = udp_tx_bps.saturating_mul(95) / 100;
    let bbr_goodput = cur
        .bandwidth_estimate_bps
        .map(|bits| (bits / 8).saturating_mul(90) / 100)
        .unwrap_or(0)
        .min(udp_tx_bps.saturating_mul(2));
    let tx_goodput_bps = wire_goodput.max(bbr_goodput);

    let rx_goodput_bps = udp_rx_bps.saturating_mul(95) / 100;
    let (pressured, rx_busy) = match purpose {
        WindowPurpose::PrimarySetup => {
            let rx_busy = stream_rx_bps >= MIN_LOAD_BYTES_PER_SEC
                && udp_rx_bps >= MIN_LOAD_BYTES_PER_SEC
                && streams.total_rx > 0
                && u128::from(streams.bulk_rx) * HIGH_BW_SHARE_DEN
                    >= u128::from(streams.total_rx) * HIGH_BW_SHARE_NUM;
            (high_load && high_bw_dominant && link_bottlenecked, rx_busy)
        }
        WindowPurpose::AuxiliaryAdmission => {
            // Load reports, ACKs and keepalives also advance wire counters. Even an
            // open business stream may be idle, so require actual application
            // writes before attributing network pressure to auxiliary TX load.
            // A pending write independently preserves pressure without progress.
            let tx_active = streams.total_tx > 0;
            let send_limited =
                not_app_limited && (d_pacing_lim > 0 || bw_saturated || cwnd_saturated);
            let occupied = streams.tx_backpressured
                || (streams.has_eligible_open && d_flow_blocked > 0)
                || (tx_active && (send_limited || queue_inflated || loss_pressure));
            // ACKs and keepalives alone do not establish receive-side business load.
            (occupied, streams.total_rx > 0)
        }
    };

    WindowAssessment {
        pressured,
        rx_busy,
        rx_congested: rx_busy && rx_queue_inflated,
        tx_goodput_bps,
        rx_goodput_bps,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TriggerDirection {
    Tx,
    Rx,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TriggerSignal {
    pub(super) direction: TriggerDirection,
    pub(super) tx_goodput_bps: Option<u64>,
    pub(super) rx_goodput_bps: Option<u64>,
}

/// Tracks directional primary pressure with release hysteresis and an unloaded RTT baseline
/// so sustained downloads (>15 s) do not lose RX congestion signals when `min_rtt`'s sliding
/// window assimilates standing queue delay.
#[derive(Debug, Default)]
pub(super) struct DirectionalPressure {
    path_id: Option<PathId>,
    rx_baseline_rtt: Option<Duration>,
    tx_hold: u8,
    rx_hold: u8,
}

impl DirectionalPressure {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn rx_baseline_for(&self, path_id: PathId) -> Option<Duration> {
        (self.path_id == Some(path_id))
            .then_some(self.rx_baseline_rtt)
            .flatten()
    }

    /// Update unloaded baseline RTT and directional overflow pressure flags `(tx, rx)`.
    pub(super) fn update(
        &mut self,
        cur: &PathSnapshot,
        assessment: WindowAssessment,
    ) -> (bool, bool) {
        if self.path_id != Some(cur.path_id) {
            self.path_id = Some(cur.path_id);
            self.rx_baseline_rtt = (!cur.min_rtt.is_zero()).then_some(cur.min_rtt);
            self.tx_hold = 0;
            self.rx_hold = 0;
        } else if !cur.min_rtt.is_zero() {
            if !assessment.rx_busy && !assessment.pressured {
                self.rx_baseline_rtt = Some(cur.min_rtt);
            } else {
                self.rx_baseline_rtt = Some(
                    self.rx_baseline_rtt
                        .map_or(cur.min_rtt, |prev| prev.min(cur.min_rtt)),
                );
            }
        }

        if assessment.pressured {
            self.tx_hold = PRESSURE_HOLD_WINDOWS;
        } else {
            self.tx_hold = self.tx_hold.saturating_sub(1);
        }

        if assessment.rx_congested {
            self.rx_hold = PRESSURE_HOLD_WINDOWS;
        } else if self.rx_hold > 0 && assessment.rx_busy {
            // Once RX congestion has latched on a saturated download, keep overflow active
            // while receive load remains high unless RTT clearly returned to unloaded baseline.
            let recovered = self
                .rx_baseline_rtt
                .is_some_and(|base| cur.rtt < base.saturating_add(QUEUE_INFLATION_FLOOR / 2));
            if recovered {
                self.rx_hold = self.rx_hold.saturating_sub(1);
            }
        } else {
            self.rx_hold = self.rx_hold.saturating_sub(1);
        }

        (self.tx_hold > 0, self.rx_hold > 0)
    }
}

#[derive(Debug, Default)]
pub(super) struct PressureTracker {
    streak: u8,
    tx_sum: u128,
    rx_sum: u128,
    rx_busy_ticks: u8,
    rx_only_streak: u8,
    rx_only_sum: u128,
}

impl PressureTracker {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(super) fn observe(
        &mut self,
        assessment: WindowAssessment,
        allow_rx_fallback: bool,
    ) -> Option<TriggerSignal> {
        if assessment.pressured {
            self.rx_only_streak = 0;
            self.rx_only_sum = 0;
            self.streak = self.streak.saturating_add(1);
            self.tx_sum = self
                .tx_sum
                .saturating_add(u128::from(assessment.tx_goodput_bps));
            if assessment.rx_busy {
                self.rx_sum = self
                    .rx_sum
                    .saturating_add(u128::from(assessment.rx_goodput_bps));
                self.rx_busy_ticks = self.rx_busy_ticks.saturating_add(1);
            }

            if self.streak < REQUIRED_STREAK {
                return None;
            }
            let ticks = u128::from(self.streak);
            let signal = TriggerSignal {
                direction: TriggerDirection::Tx,
                tx_goodput_bps: Some((self.tx_sum / ticks) as u64),
                rx_goodput_bps: (self.rx_busy_ticks >= REQUIRED_STREAK / 2 + 1)
                    .then(|| (self.rx_sum / u128::from(self.rx_busy_ticks)) as u64),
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
            if self.rx_only_streak >= RX_FALLBACK_STREAK {
                let signal = TriggerSignal {
                    direction: TriggerDirection::Rx,
                    tx_goodput_bps: None,
                    rx_goodput_bps: Some(
                        (self.rx_only_sum / u128::from(self.rx_only_streak)) as u64,
                    ),
                };
                self.reset();
                return Some(signal);
            }
        } else {
            self.rx_only_streak = 0;
            self.rx_only_sum = 0;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saturated_snapshots() -> (PathSnapshot, PathSnapshot) {
        let prev = PathSnapshot {
            path_id: PathId::ZERO,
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
        let migrated = PathSnapshot {
            path_id: PathId::MAX,
            ..cur
        };
        assert!(!evaluate_window(&prev, &migrated, bulk_streams, MONITOR_INTERVAL).pressured);
    }

    #[test]
    fn slow_auxiliary_saturation_blocks_admission_below_primary_setup_floor() {
        use super::super::load::Load;
        use paxri_core::session::FileDirection;

        let (prev, fast) = saturated_snapshots();
        let slow = PathSnapshot {
            // 62.5 kB in 500 ms = 1 Mbps: fully occupied, below the setup floor.
            udp_tx_bytes: prev.udp_tx_bytes + 62_500,
            bandwidth_estimate_bps: Some(1_000_000),
            cwnd: 16 * 1024,
            bytes_in_flight: 14 * 1024,
            rtt: Duration::from_millis(100),
            min_rtt: Duration::from_millis(100),
            ..fast
        };
        let streams = StreamWindow {
            total_tx: 60_000,
            has_eligible_open: true,
            ..Default::default()
        };
        assert!(!evaluate_window(&prev, &slow, streams, MONITOR_INTERVAL).pressured);
        let auxiliary = evaluate_auxiliary_window(&prev, &slow, streams, MONITOR_INTERVAL, None);
        assert!(auxiliary.pressured);
        let now = tokio::time::Instant::now();
        let mut load = Load::default();
        load.observe(now, auxiliary.pressured, auxiliary.rx_congested);
        assert!(!load.admit(now, Some(FileDirection::Upload), 1));

        // A slow, queued download also needs to block additional downloads.
        let rx_prev = PathSnapshot {
            path_id: PathId::ZERO,
            rtt: Duration::from_millis(150),
            min_rtt: Duration::from_millis(100),
            ..Default::default()
        };
        let rx_cur = PathSnapshot {
            udp_rx_bytes: 62_500,
            ..rx_prev
        };
        let rx_streams = StreamWindow {
            total_rx: 60_000,
            has_eligible_open: true,
            ..Default::default()
        };
        assert!(!evaluate_window(&rx_prev, &rx_cur, rx_streams, MONITOR_INTERVAL).rx_congested);
        let auxiliary =
            evaluate_auxiliary_window(&rx_prev, &rx_cur, rx_streams, MONITOR_INTERVAL, None);
        assert!(auxiliary.rx_congested);
        load.observe(now, auxiliary.pressured, auxiliary.rx_congested);
        assert!(!load.admit(now, Some(FileDirection::Download), 1));
    }

    #[test]
    fn stalled_auxiliary_writes_stay_occupied_without_bytes_or_repeated_blocked_frames() {
        let tracker = TrafficTracker::default();
        let forward = tracker.register(0);
        let terminal = tracker.register(1);
        let before = PathSnapshot::default();
        let blocked = PathSnapshot {
            data_blocked: 1,
            ..before
        };
        let first = tracker.sample(MONITOR_INTERVAL);
        assert!(
            evaluate_auxiliary_window(&before, &blocked, first, MONITOR_INTERVAL, None,).pressured
        );

        forward.set_write_pending(true);
        terminal.set_write_pending(true);
        for _ in 0..3 {
            let window = tracker.sample(MONITOR_INTERVAL);
            assert_eq!(window.total_tx, 0);
            assert!(window.tx_backpressured);
            // No new DATA_BLOCKED frame and no payload progress in later windows.
            assert!(
                evaluate_auxiliary_window(&blocked, &blocked, window, MONITOR_INTERVAL, None,)
                    .pressured
            );
            assert!(!evaluate_window(&blocked, &blocked, window, MONITOR_INTERVAL).pressured);
        }

        forward.set_write_pending(false);
        let idle = tracker.sample(MONITOR_INTERVAL);
        assert!(
            !idle.tx_backpressured,
            "interactive streams do not block auxiliary admission"
        );
        assert!(
            !evaluate_auxiliary_window(&blocked, &blocked, idle, MONITOR_INTERVAL, None,).pressured
        );

        forward.set_write_pending(true);
        tracker.close(&forward);
        assert!(!tracker.sample(MONITOR_INTERVAL).tx_backpressured);
    }

    #[test]
    fn idle_auxiliary_observation_is_unpressured_even_with_stale_congestion_stats() {
        let (_, snapshot) = saturated_snapshots();
        let snapshot = PathSnapshot {
            rtt: Duration::from_millis(100),
            min_rtt: Duration::from_millis(10),
            ..snapshot
        };
        let streams = StreamWindow {
            has_eligible_open: true,
            ..Default::default()
        };
        let idle = evaluate_auxiliary_window(
            &snapshot,
            &snapshot,
            streams,
            MONITOR_INTERVAL,
            Some(Duration::from_millis(10)),
        );
        assert!(!idle.pressured);
        assert!(!idle.rx_busy);
        assert!(!idle.rx_congested);
    }

    #[test]
    fn auxiliary_control_traffic_does_not_block_idle_stream_admission() {
        use super::super::load::Load;

        let (_, snapshot) = saturated_snapshots();
        let mut before = PathSnapshot {
            rtt: Duration::from_millis(100),
            min_rtt: Duration::from_millis(10),
            ..snapshot
        };
        let now = tokio::time::Instant::now();
        for has_eligible_open in [false, true] {
            let mut load = Load::default();
            for tick in 1..=8 {
                // A load report and its ACK keep the wire active every 500 ms,
                // including while a long-lived forwarded TCP stream is idle.
                let after = PathSnapshot {
                    udp_tx_bytes: before.udp_tx_bytes + 128,
                    udp_rx_bytes: before.udp_rx_bytes + 64,
                    sent_packets: before.sent_packets + 1,
                    pacing_limited_events: before.pacing_limited_events + 1,
                    ..before
                };
                let streams = StreamWindow {
                    has_eligible_open,
                    ..Default::default()
                };
                let idle = evaluate_auxiliary_window(
                    &before,
                    &after,
                    streams,
                    MONITOR_INTERVAL,
                    Some(Duration::from_millis(10)),
                );
                assert!(!idle.pressured);
                assert!(!idle.rx_busy);
                assert!(!idle.rx_congested);
                let observed_at = now + MONITOR_INTERVAL * tick;
                load.observe(observed_at, idle.pressured, idle.rx_congested);
                assert!(load.admit(observed_at, None, usize::from(has_eligible_open)));

                // Pending business writes must still block admission even when
                // no application payload progresses during this same interval.
                if has_eligible_open {
                    assert!(
                        evaluate_auxiliary_window(
                            &before,
                            &after,
                            StreamWindow {
                                tx_backpressured: true,
                                ..streams
                            },
                            MONITOR_INTERVAL,
                            None,
                        )
                        .pressured
                    );
                }
                before = after;
            }
        }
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
        assert!(tracker.observe(pressured(2_000_000), false).is_none());
        assert!(tracker.observe(pressured(2_200_000), false).is_none());
        // An idle gap resets the streak.
        assert!(tracker.observe(idle, false).is_none());
        assert!(tracker.observe(pressured(2_000_000), false).is_none());
        assert!(tracker.observe(pressured(2_400_000), false).is_none());
        let trigger = tracker
            .observe(pressured(2_200_000), false)
            .expect("third consecutive window triggers");
        assert_eq!(trigger.direction, TriggerDirection::Tx);
        assert_eq!(trigger.tx_goodput_bps, Some(2_200_000));
        assert_eq!(trigger.rx_goodput_bps, None);
        // Streak resets after emitting a trigger.
        assert!(tracker.observe(pressured(2_200_000), false).is_none());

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
            assert!(tracker.observe(rx_congested, true).is_none());
        }
        let rx_trigger = tracker
            .observe(rx_congested, true)
            .expect("sixth congested RX window triggers multi-NIC fallback");
        assert_eq!(rx_trigger.direction, TriggerDirection::Rx);
        assert_eq!(rx_trigger.tx_goodput_bps, None);
        assert_eq!(rx_trigger.rx_goodput_bps, Some(1_800_000));
    }

    #[test]
    fn traffic_tracker_classifies_streams_by_priority_and_prunes_closed() {
        let tracker = TrafficTracker::default();
        tracker.start_sampling();
        let term = tracker.register(1);
        let forward = tracker.register(0);
        let file = tracker.register(-1);

        term.record_tx(100_000);
        forward.record_tx(200_000); // 400 KiB/s in 500ms -> high-bw
        file.record_tx(300_000);
        tracker.close(&file);

        let window = tracker.sample(MONITOR_INTERVAL);
        assert_eq!(window.total_tx, 600_000);
        assert_eq!(window.bulk_tx, 500_000);
        assert!(window.has_eligible_open); // forward is still open

        // After closing forward, no eligible streams remain open.
        tracker.close(&forward);
        let next = tracker.sample(MONITOR_INTERVAL);
        assert_eq!(next.total_tx, 0);
        assert!(!next.has_eligible_open);
    }

    #[test]
    fn directional_pressure_separates_tx_rx_applies_hysteresis_and_survives_min_rtt_drift() {
        let mut dp = DirectionalPressure::default();
        let idle_snap = PathSnapshot {
            path_id: PathId::ZERO,
            rtt: Duration::from_millis(20),
            min_rtt: Duration::from_millis(20),
            ..Default::default()
        };
        let idle = WindowAssessment {
            pressured: false,
            rx_busy: false,
            rx_congested: false,
            tx_goodput_bps: 0,
            rx_goodput_bps: 0,
        };
        assert_eq!(dp.update(&idle_snap, idle), (false, false));
        assert_eq!(
            dp.rx_baseline_for(PathId::ZERO),
            Some(Duration::from_millis(20))
        );

        // Sustained RX download: even after 15s when noq's sliding min_rtt drifts up to 90ms,
        // the preserved unloaded baseline (20ms) keeps rx_congested and rx_pressured active.
        let prev = PathSnapshot {
            path_id: PathId::ZERO,
            udp_rx_bytes: 1_000_000,
            rtt: Duration::from_millis(95),
            min_rtt: Duration::from_millis(90),
            ..Default::default()
        };
        let cur = PathSnapshot {
            udp_rx_bytes: prev.udp_rx_bytes + 1_200_000,
            ..prev
        };
        let rx_streams = StreamWindow {
            total_rx: 1_100_000,
            bulk_rx: 1_100_000,
            has_eligible_open: true,
            ..Default::default()
        };
        let assessment = evaluate_window_with_baseline(
            &prev,
            &cur,
            rx_streams,
            MONITOR_INTERVAL,
            dp.rx_baseline_for(PathId::ZERO),
        );
        assert!(!assessment.pressured);
        assert!(assessment.rx_busy);
        assert!(assessment.rx_congested);
        assert_eq!(dp.update(&cur, assessment), (false, true));

        // One transient non-busy window does not immediately clear RX pressure (hysteresis).
        assert_eq!(dp.update(&idle_snap, idle), (false, true));
        // Second consecutive idle window releases RX pressure cleanly.
        assert_eq!(dp.update(&idle_snap, idle), (false, false));

        // TX-only pressure sets TX without setting RX, and path migration resets both.
        let tx_only = WindowAssessment {
            pressured: true,
            rx_busy: false,
            rx_congested: false,
            tx_goodput_bps: 2_000_000,
            rx_goodput_bps: 0,
        };
        assert_eq!(dp.update(&cur, tx_only), (true, false));
        let migrated = PathSnapshot {
            path_id: PathId::MAX,
            ..idle_snap
        };
        assert_eq!(dp.update(&migrated, idle), (false, false));
    }
}
