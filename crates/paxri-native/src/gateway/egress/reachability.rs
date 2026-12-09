//! Per-binding reachability observations, not bandwidth scores.
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

const SUCCESS_AGE: Duration = Duration::from_secs(600);
const FAILURE_AGE: Duration = Duration::from_secs(60);
const CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reachability {
    Unknown,
    Reachable(Option<Duration>),
    Failed,
}

impl Reachability {
    /// Prefer a reachable carrier, then an untested one. Failures remain fallbacks.
    pub(crate) fn rank(self) -> (u8, Duration) {
        match self {
            Self::Reachable(rtt) => (0, rtt.unwrap_or(Duration::MAX)),
            Self::Unknown => (1, Duration::ZERO),
            Self::Failed => (2, Duration::ZERO),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    at: Instant,
    result: Reachability,
}

#[derive(Debug)]
pub(super) struct Observations<K>(BTreeMap<K, Sample>);

impl<K> Default for Observations<K> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<K: Ord> Observations<K> {
    pub(super) fn get(&self, key: &K) -> Reachability {
        self.0.get(key).map_or(Reachability::Unknown, |sample| {
            let age = match sample.result {
                Reachability::Failed => FAILURE_AGE,
                _ => SUCCESS_AGE,
            };
            if sample.at.elapsed() < age {
                sample.result
            } else {
                Reachability::Unknown
            }
        })
    }

    pub(super) fn record(&mut self, key: K, result: Reachability) {
        // A successful allocation confirms reachability, but cannot renew an
        // old RTT measurement. Keep its original expiry if it is still fresh.
        if result == Reachability::Reachable(None)
            && matches!(self.get(&key), Reachability::Reachable(Some(_)))
        {
            return;
        }
        self.0.insert(
            key,
            Sample {
                at: Instant::now(),
                result,
            },
        );
        if self.0.len() > CAPACITY {
            // Bounded across arbitrary peer addresses or removed directory nodes.
            let mut entries = std::mem::take(&mut self.0).into_iter().collect::<Vec<_>>();
            entries.sort_unstable_by_key(|(_, sample)| sample.at);
            self.0.extend(entries.into_iter().skip(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn failure_expires_and_success_without_rtt_preserves_measurement() {
        let mut cache = Observations::default();
        cache.record(1, Reachability::Failed);
        cache.record(2, Reachability::Reachable(Some(Duration::from_millis(12))));
        assert_eq!(cache.get(&1), Reachability::Failed);
        tokio::time::advance(FAILURE_AGE).await;
        assert_eq!(cache.get(&1), Reachability::Unknown);
        cache.record(2, Reachability::Reachable(None));
        assert_eq!(
            cache.get(&2),
            Reachability::Reachable(Some(Duration::from_millis(12)))
        );
        tokio::time::advance(SUCCESS_AGE).await;
        assert_eq!(cache.get(&2), Reachability::Unknown);
    }
}
