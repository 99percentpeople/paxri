//! Confirm a healthy path change using fresh observations of both paths.
use super::{FourTuple, MARGIN, Score};
use std::time::{Duration, Instant};

const CONFIRMATIONS: u8 = 3;
const MIN_INTERVAL: Duration = Duration::from_secs(1);
const MAX_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
    pub acks: u64,
    pub stream_frames: u64,
    pub quiet_cost: Duration,
    pub rtt: Duration,
    pub bytes: u64,
}

impl Sample {
    fn fresh(self, old: Self) -> bool {
        self.acks > old.acks || self.rtt != old.rtt
    }
}

#[derive(Debug)]
pub(super) struct Challenge {
    current: FourTuple,
    candidate: FourTuple,
    at: Instant,
    samples: [Sample; 2],
    wins: u8,
}

impl Challenge {
    pub fn confirm(
        pending: &mut Option<Self>,
        now: Instant,
        current: &FourTuple,
        candidate: &FourTuple,
        samples: [Sample; 2],
        old: Score,
        new: Score,
    ) -> bool {
        if current == candidate || !new.replaces(old) {
            *pending = None;
            return false;
        }
        let run = pending.get_or_insert_with(|| Self {
            current: current.clone(),
            candidate: candidate.clone(),
            at: now,
            samples,
            wins: 1,
        });
        let elapsed = now.duration_since(run.at);
        if run.current != *current || run.candidate != *candidate || elapsed > MAX_INTERVAL {
            *run = Self {
                current: current.clone(),
                candidate: candidate.clone(),
                at: now,
                samples,
                wins: 1,
            };
            return false;
        }
        if elapsed < MIN_INTERVAL || !samples.iter().zip(run.samples).all(|(a, b)| a.fresh(b)) {
            return false;
        }
        // An idle standby doesn't carry the incumbent's queue. Even a slower
        // link can saturate below 1 MiB/s. Keep both relay legs in the baseline.
        let bytes = samples[0].bytes.saturating_sub(run.samples[0].bytes);
        let baseline = samples[0].quiet_cost;
        let queued = old.cost > baseline + (baseline / 4).max(Duration::from_millis(20));
        let flowing = samples[0].stream_frames > run.samples[0].stream_frames;
        let busy = flowing && (queued || bytes as u128 * 1000 >= elapsed.as_millis() * 1024 * 1024);
        let clear_gain = new.cost + MARGIN.max(baseline / 5) <= baseline;
        let needs_headroom = busy && new.relay && new.fallback == old.fallback;
        run.wins = if needs_headroom && !clear_gain {
            0
        } else {
            run.wins + 1
        };
        run.at = now;
        run.samples = samples;
        if run.wins >= CONFIRMATIONS {
            *pending = None;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(port: u16) -> FourTuple {
        FourTuple::Ip {
            local: None,
            remote: ([127, 0, 0, 1], port).into(),
        }
    }

    #[test]
    fn only_new_measurements_on_both_paths_confirm_the_same_challenger() {
        let start = Instant::now();
        let mut pending = None;
        let mut check = |second, ack: [u64; 2], gain: u64, standby, bytes| {
            let samples = ack.map(|acks| Sample {
                acks,
                stream_frames: bytes / 1200,
                quiet_cost: Duration::from_millis(100),
                bytes,
                rtt: Duration::from_millis(80),
            });
            let score = |ms| Score {
                cost: Duration::from_millis(ms),
                fallback: false,
                relay: true,
            };
            Challenge::confirm(
                &mut pending,
                start + Duration::from_secs(second),
                &route(1),
                &route(standby),
                samples,
                score(100),
                score(100u64 - gain),
            )
        };
        assert!(!check(0, [1, 1], 30, 2, 0));
        assert!(!check(0, [2, 2], 30, 2, 0)); // duplicate callback in one probe round
        assert!(!check(1, [3, 1], 30, 2, 0)); // standby still has the old reading
        assert!(!check(2, [4, 2], 30, 2, 0));
        assert!(!check(3, [5, 3], 4, 2, 0)); // lost the lead
        assert!(!check(4, [6, 4], 30, 2, 0));
        assert!(!check(5, [7, 5], 30, 3, 0)); // competing standby changed
        assert!(!check(6, [8, 6], 30, 3, 0));
        assert!(check(7, [9, 7], 30, 3, 0));
        for sec in 8..13 {
            assert!(!check(sec, [sec, sec], 10, 3, sec * 2_000_000));
        }
        for sec in 13..15 {
            assert!(!check(sec, [sec, sec], 25, 3, sec * 2_000_000));
        }
        assert!(check(15, [15, 15], 25, 3, 30_000_000));
    }

    #[test]
    fn a_saturated_slow_relay_keeps_its_unloaded_latency_for_comparison() {
        let start = Instant::now();
        let mut pending = None;
        let ms = Duration::from_millis;
        let score = |cost| Score { cost: ms(cost), relay: true, fallback: false };
        for i in 0..8 {
            let active = Sample { acks: i, stream_frames: 10 * i, quiet_cost: ms(80), rtt: ms(900), bytes: i * 15_000 };
            let backup = Sample { quiet_cost: ms(180), rtt: ms(180), ..active };
            assert!(!Challenge::confirm(&mut pending, start + Duration::from_secs(i),
                &route(1), &route(2), [active, backup], score(900), score(180)));
        }
    }
}
