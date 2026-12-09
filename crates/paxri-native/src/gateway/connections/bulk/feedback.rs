//! Fresh peer pressure complements local observations without synthetic traffic or rate estimates.
use super::protocol::LoadReport;
use paxri_core::session::FileDirection;
use std::time::Duration;
use tokio::time::Instant;

const MAX_REPORT_AGE: Duration = Duration::from_secs(2);

#[derive(Debug, Default)]
pub(super) struct PeerLoad {
    required: bool,
    observed_at: Option<Instant>,
    report: LoadReport,
}

impl PeerLoad {
    pub(super) fn new(required: bool) -> Self {
        Self {
            required,
            ..Default::default()
        }
    }

    pub(super) fn observe(&mut self, now: Instant, report: LoadReport) {
        self.observed_at = Some(now);
        self.report = report;
    }

    fn fresh(&self, now: Instant) -> bool {
        self.observed_at
            .is_some_and(|at| now.saturating_duration_since(at) <= MAX_REPORT_AGE)
    }

    /// Combine only at the scheduling decision. Callers must continue reporting
    /// their raw local observations, so reflected pressure cannot sustain itself.
    pub(super) fn primary_pressure(
        &self,
        now: Instant,
        local_tx: bool,
        local_rx: bool,
    ) -> (bool, bool) {
        if self.fresh(now) {
            (
                local_tx || self.report.primary_rx,
                local_rx || self.report.primary_tx,
            )
        } else {
            (local_tx, local_rx)
        }
    }

    /// The peer's TX is our download and its RX is our upload. An idle link may
    /// admit its first real stream before feedback; an occupied link requires a
    /// current report when feedback is enabled. Local pacing is enforced by Load.
    pub(super) fn admits(
        &self,
        now: Instant,
        direction: Option<FileDirection>,
        active_streams: usize,
    ) -> bool {
        if !self.fresh(now) {
            return !self.required || active_streams == 0;
        }
        let pressured = match direction {
            Some(FileDirection::Upload) => self.report.auxiliary_rx,
            Some(FileDirection::Download) => self.report.auxiliary_tx,
            None => self.report.auxiliary_tx || self.report.auxiliary_rx,
        };
        !pressured
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_pressure_maps_peer_directions_and_preserves_local_observations() {
        let now = Instant::now();
        let mut peer = PeerLoad::new(true);
        peer.observe(
            now,
            LoadReport {
                primary_tx: true,
                ..Default::default()
            },
        );
        assert_eq!(peer.primary_pressure(now, false, false), (false, true));
        assert_eq!(peer.primary_pressure(now, true, false), (true, true));

        peer.observe(
            now,
            LoadReport {
                primary_rx: true,
                ..Default::default()
            },
        );
        assert_eq!(peer.primary_pressure(now, false, false), (true, false));
        assert_eq!(peer.primary_pressure(now, false, true), (true, true));
        // A read does not write the combined result back into the report.
        assert!(!peer.report.primary_tx);
        assert!(peer.report.primary_rx);
    }

    #[test]
    fn auxiliary_pressure_blocks_the_matching_local_direction() {
        let now = Instant::now();
        for (tx, rx, upload, download, bidirectional) in [
            (false, false, true, true, true),
            (true, false, true, false, false),
            (false, true, false, true, false),
            (true, true, false, false, false),
        ] {
            let mut peer = PeerLoad::new(true);
            peer.observe(
                now,
                LoadReport {
                    auxiliary_tx: tx,
                    auxiliary_rx: rx,
                    ..Default::default()
                },
            );
            assert_eq!(peer.admits(now, Some(FileDirection::Upload), 1), upload);
            assert_eq!(peer.admits(now, Some(FileDirection::Download), 1), download);
            assert_eq!(peer.admits(now, None, 1), bidirectional);
            // Auxiliary feedback alone does not manufacture primary pressure.
            assert_eq!(peer.primary_pressure(now, false, false), (false, false));
        }
    }

    #[test]
    fn false_reports_and_expiry_clear_only_peer_pressure() {
        let now = Instant::now();
        let mut peer = PeerLoad::new(true);
        peer.observe(
            now,
            LoadReport {
                primary_tx: true,
                primary_rx: true,
                auxiliary_tx: true,
                auxiliary_rx: true,
            },
        );
        let boundary = now + MAX_REPORT_AGE;
        assert_eq!(peer.primary_pressure(boundary, false, false), (true, true));
        assert!(!peer.admits(boundary, None, 0));

        let expired = boundary + Duration::from_millis(1);
        assert_eq!(peer.primary_pressure(expired, true, false), (true, false));
        assert!(peer.admits(expired, None, 0));
        assert!(!peer.admits(expired, None, 1));

        peer.observe(expired, LoadReport::default());
        assert_eq!(peer.primary_pressure(expired, false, false), (false, false));
        assert_eq!(peer.primary_pressure(expired, false, true), (false, true));
        assert!(peer.admits(expired, None, 1));
    }

    #[test]
    fn an_idle_link_can_start_but_active_streams_require_fresh_feedback() {
        let now = Instant::now();
        let mut peer = PeerLoad::new(true);
        for direction in [
            Some(FileDirection::Upload),
            Some(FileDirection::Download),
            None,
        ] {
            assert!(peer.admits(now, direction, 0));
            assert!(!peer.admits(now, direction, 1));
        }
        peer.observe(now, LoadReport::default());
        assert!(peer.admits(now, None, 1));
        assert!(!peer.admits(now + MAX_REPORT_AGE + Duration::from_millis(1), None, 1));
    }

    #[test]
    fn optional_feedback_still_respects_fresh_pressure() {
        let now = Instant::now();
        let mut peer = PeerLoad::new(false);
        assert!(peer.admits(now, None, 3));
        peer.observe(
            now,
            LoadReport {
                auxiliary_tx: true,
                ..Default::default()
            },
        );
        assert!(!peer.admits(now, Some(FileDirection::Download), 0));
        assert!(!peer.admits(now, Some(FileDirection::Download), 3));
        assert!(peer.admits(now, Some(FileDirection::Upload), 3));
        let expired = now + MAX_REPORT_AGE + Duration::from_millis(1);
        assert!(peer.admits(expired, Some(FileDirection::Download), 3));
    }

    #[test]
    fn primary_reports_do_not_create_auxiliary_load_or_admission_credit() {
        let now = Instant::now();
        let mut peer = PeerLoad::new(true);
        peer.observe(
            now,
            LoadReport {
                primary_tx: true,
                ..Default::default()
            },
        );
        assert!(peer.admits(now, None, 1));
        assert!(peer.admits(now, None, 1));
        // This component conveys pressure bits only; local Load owns pacing and
        // a new report neither generates payload nor measures throughput.
        peer.observe(
            now,
            LoadReport {
                primary_tx: true,
                auxiliary_tx: true,
                ..Default::default()
            },
        );
        assert!(!peer.admits(now, Some(FileDirection::Download), 1));
        peer.observe(
            now,
            LoadReport {
                primary_tx: true,
                ..Default::default()
            },
        );
        assert!(peer.admits(now, Some(FileDirection::Download), 1));
    }
}
