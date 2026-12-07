//! Confirm a healthy path change using fresh observations of both paths.
use super::{FourTuple, Score};
use std::time::{Duration, Instant};

const CONFIRMATIONS: u8 = 3;
const MIN_INTERVAL: Duration = Duration::from_secs(1);
const MAX_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
    pub acks: u64,
    pub rtt: Duration,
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
        run.wins += 1;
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
        let mut check = |second, ack: [u64; 2], gain: u64, standby| {
            let samples = ack.map(|acks| Sample {
                acks,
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
        assert!(!check(0, [1, 1], 30, 2));
        assert!(!check(0, [2, 2], 30, 2)); // duplicate callback in one probe round
        assert!(!check(1, [3, 1], 30, 2)); // standby still has the old reading
        assert!(!check(2, [4, 2], 30, 2));
        assert!(!check(3, [5, 3], 4, 2)); // lost the lead
        assert!(!check(4, [6, 4], 30, 2));
        assert!(!check(5, [7, 5], 30, 3)); // competing standby changed
        assert!(!check(6, [8, 6], 30, 3));
        assert!(check(7, [9, 7], 30, 3));
    }

    #[test]
    fn queued_srtt_spikes_do_not_displace_a_lower_windowed_min_rtt_path() {
        let start = Instant::now();
        let mut pending = None;
        let ms = Duration::from_millis;
        let score = |cost| Score { cost: ms(cost), relay: true, fallback: false };
        for i in 0..8 {
            // Active path SRTT spikes to 900 ms under load while its windowed min RTT stays 80 ms.
            let active = Sample { acks: i, rtt: ms(900) };
            let backup = Sample { acks: i, rtt: ms(180) };
            assert!(!Challenge::confirm(&mut pending, start + Duration::from_secs(i),
                &route(1), &route(2), [active, backup], score(80), score(180)));
        }
    }
}
