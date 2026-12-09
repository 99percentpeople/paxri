//! Passive admission paced by observations of real auxiliary traffic.
use paxri_core::session::FileDirection;
use std::time::Duration;
use tokio::time::Instant;

const MAX_OBSERVATION_AGE: Duration = Duration::from_secs(2);

/// Limits each active generation to one new outgoing stream per observation.
///
/// The first stream after the link becomes idle may start without fresh telemetry,
/// allowing real traffic to produce another observation. A fresh pressure signal
/// still blocks that stream in its affected direction until it clears or expires.
#[derive(Debug, Default)]
pub(super) struct Load {
    observed_at: Option<Instant>,
    epoch: u64,
    last_admitted_epoch: Option<u64>,
    tx_pressured: bool,
    rx_pressured: bool,
}

impl Load {
    pub(super) fn observe(&mut self, now: Instant, tx_pressured: bool, rx_pressured: bool) {
        self.observed_at = Some(now);
        self.epoch = self.epoch.wrapping_add(1);
        self.tx_pressured = tx_pressured;
        self.rx_pressured = rx_pressured;
    }

    /// Called after the primary-pressure gate, with all active auxiliary streams
    /// counted, including streams accepted from the peer. The caller must serialize
    /// this admission with incrementing that stream count.
    pub(super) fn admit(
        &mut self,
        now: Instant,
        direction: Option<FileDirection>,
        active_streams: usize,
    ) -> bool {
        let fresh = self
            .observed_at
            .is_some_and(|at| now.saturating_duration_since(at) <= MAX_OBSERVATION_AGE);
        let pressured = match direction {
            Some(FileDirection::Upload) => self.tx_pressured,
            Some(FileDirection::Download) => self.rx_pressured,
            None => self.tx_pressured || self.rx_pressured,
        };
        if fresh && pressured {
            return false;
        }
        if active_streams > 0 && (!fresh || self.last_admitted_epoch == Some(self.epoch)) {
            return false;
        }

        // Reserve the epoch even for the initial stream. An immediately following
        // stream must wait for feedback, including when an observation preceded
        // the initial admission. Returning to idle starts a fresh generation.
        self.last_admitted_epoch = Some(self.epoch);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_link_admits_one_initial_stream_and_waits_for_feedback() {
        let mut load = Load::default();
        let now = Instant::now();

        assert!(load.admit(now, Some(FileDirection::Upload), 0));
        assert!(!load.admit(now, Some(FileDirection::Upload), 1));
        assert!(!load.admit(now, Some(FileDirection::Download), 1));
        assert!(!load.admit(now, None, 1));

        load.observe(now + Duration::from_millis(500), false, false);
        assert!(load.admit(now + Duration::from_millis(500), None, 1));
        assert!(!load.admit(now + Duration::from_millis(500), None, 2));
    }

    #[test]
    fn initial_stream_reserves_an_existing_observation_epoch() {
        let mut load = Load::default();
        let now = Instant::now();
        load.observe(now, false, false);

        assert!(load.admit(now, None, 0));
        assert!(!load.admit(now, None, 1));
        load.observe(now + Duration::from_millis(500), false, false);
        assert!(load.admit(now + Duration::from_millis(500), None, 1));
        assert!(!load.admit(now + Duration::from_millis(500), None, 2));
    }

    #[test]
    fn active_inbound_streams_also_require_feedback_before_outgoing_admission() {
        let mut load = Load::default();
        let now = Instant::now();

        // One stream accepted from the peer already occupies the link.
        assert!(!load.admit(now, None, 1));
        load.observe(now, false, false);
        assert!(load.admit(now, None, 1));
        assert!(!load.admit(now, None, 2));
    }

    #[test]
    fn directional_pressure_blocks_only_the_matching_direction() {
        for (tx, rx, upload, download, bidirectional) in [
            (false, false, true, true, true),
            (true, false, false, true, false),
            (false, true, true, false, false),
            (true, true, false, false, false),
        ] {
            for (direction, expected) in [
                (Some(FileDirection::Upload), upload),
                (Some(FileDirection::Download), download),
                (None, bidirectional),
            ] {
                let mut load = Load::default();
                let now = Instant::now();
                load.observe(now, tx, rx);
                assert_eq!(
                    load.admit(now, direction, 1),
                    expected,
                    "tx={tx}, rx={rx}, direction={direction:?}"
                );
            }
        }
    }

    #[test]
    fn stale_observations_refuse_additional_streams() {
        let mut load = Load::default();
        let now = Instant::now();
        load.observe(now, false, false);

        assert!(!load.admit(
            now + MAX_OBSERVATION_AGE + Duration::from_millis(1),
            None,
            1,
        ));
        // A new observation is usable at the inclusive freshness boundary.
        load.observe(now + Duration::from_secs(3), false, false);
        assert!(load.admit(now + Duration::from_secs(3) + MAX_OBSERVATION_AGE, None, 1));
    }

    #[test]
    fn idle_generation_can_restart_after_telemetry_expires() {
        let mut load = Load::default();
        let now = Instant::now();
        load.observe(now, false, false);
        assert!(load.admit(now, None, 0));
        assert!(!load.admit(now, None, 1));

        // The previous stream has ended. A new generation can provide feedback
        // even though the last observation is stale and its epoch was consumed.
        let later = now + MAX_OBSERVATION_AGE + Duration::from_millis(1);
        assert!(load.admit(later, None, 0));
        assert!(!load.admit(later, None, 1));
        load.observe(later + Duration::from_millis(500), false, false);
        assert!(load.admit(later + Duration::from_millis(500), None, 1));
        assert!(!load.admit(later + Duration::from_millis(500), None, 2));
    }

    #[test]
    fn fresh_pressure_blocks_an_idle_restart_but_cannot_block_it_forever() {
        let mut load = Load::default();
        let now = Instant::now();
        load.observe(now, true, false);

        assert!(!load.admit(now, Some(FileDirection::Upload), 0));
        assert!(!load.admit(now, None, 0));
        let later = now + MAX_OBSERVATION_AGE + Duration::from_millis(1);
        assert!(load.admit(later, Some(FileDirection::Upload), 0));
        assert!(!load.admit(later, Some(FileDirection::Upload), 1));
    }

    #[test]
    fn epoch_wrap_still_requires_a_new_observation_between_admissions() {
        let now = Instant::now();
        let mut load = Load {
            observed_at: Some(now),
            epoch: u64::MAX,
            last_admitted_epoch: Some(u64::MAX),
            ..Default::default()
        };
        assert!(!load.admit(now, None, 1));
        load.observe(now + Duration::from_millis(500), false, false);
        assert_eq!(load.epoch, 0);
        assert!(load.admit(now + Duration::from_millis(500), None, 1));
        assert!(!load.admit(now + Duration::from_millis(500), None, 2));
    }
}
