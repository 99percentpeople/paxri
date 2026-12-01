//! Delivery of the unpair notices committed by the desktop and embedded gateways.
use super::{NativeTransport, pairing::UnpairAck};
use anyhow::Result;
use futures_util::{StreamExt, stream::FuturesUnordered};
use paxri_config::{Config, PendingUnpair};
use paxri_core::connection::unix_time_ms;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::{sync::{Semaphore, watch}, time::{Instant, sleep_until, timeout_at}};

const CONFIRMATION_WINDOW: Duration = Duration::from_secs(120);
const MAX_PARALLEL_NOTICES: usize = 4;
const RETRY_INTERVAL: Duration = Duration::from_secs(45);

pub fn new_deadline_ms() -> i64 {
    unix_time_ms().saturating_add(CONFIRMATION_WINDOW.as_millis() as i64)
}

fn deadline(notice: &PendingUnpair) -> Instant {
    let remaining_ms = notice.expires_at_ms.unwrap_or(0).saturating_sub(unix_time_ms()).max(0);
    Instant::now() + Duration::from_millis(remaining_ms as u64).min(CONFIRMATION_WINDOW)
}

#[derive(Clone, Copy)]
pub enum Delivery {
    Expired,
    Superseded,
    Acknowledged(UnpairAck),
}

impl Delivery {
    /// Recheck inside the settings transaction after the exchange or the decision to skip it.
    pub fn can_clear(
        self,
        expected: &PendingUnpair,
        current: Option<&PendingUnpair>,
        paired: bool,
    ) -> bool {
        current == Some(expected) && (!matches!(self, Self::Superseded) || paired)
    }
}

impl NativeTransport {
    pub async fn deliver_pending_unpair(
        &self,
        id: &str,
        notice: &PendingUnpair,
        expires: Instant,
    ) -> Result<Option<Delivery>> {
        {
            let config = self.config.borrow();
            if config.pending_unpairs.get(id) != Some(notice) {
                return Ok(None);
            }
            if config.is_paired(id) {
                return Ok(Some(Delivery::Superseded));
            }
        }
        let expires = expires.min(deadline(notice));
        if Instant::now() >= expires {
            return Ok(Some(Delivery::Expired));
        }
        match timeout_at(expires, self.notify_unpair(id, notice)).await {
            Ok(ack) => Ok(Some(Delivery::Acknowledged(ack?))),
            Err(_) => Ok(Some(Delivery::Expired)),
        }
    }
}

async fn retry_notice<F: Future<Output = ()>>(
    mut config: watch::Receiver<Arc<Config>>,
    id: String,
    notice: PendingUnpair,
    slots: &Semaphore,
    deliver: &impl Fn(String, PendingUnpair, Instant) -> F,
) -> String {
    let expires = deadline(&notice);
    let mut next = Instant::now();
    loop {
        let slot = tokio::select! {
            biased;
            _ = config.wait_for(|cfg| cfg.pending_unpairs.get(&id) != Some(&notice)) => break,
            slot = async {
                sleep_until(next).await;
                // Local expiry cleanup also runs when every network slot is busy.
                tokio::select! {
                    biased;
                    _ = sleep_until(expires) => None,
                    permit = slots.acquire() => permit.ok(),
                }
            } => slot,
        };
        let expired = Instant::now() >= expires;
        deliver(id.clone(), notice.clone(), expires).await;
        drop(slot);
        let retry = Instant::now() + RETRY_INTERVAL;
        // A failed settings write after expiry can retry without opening a connection.
        next = if expired { retry } else { retry.min(expires) };
    }
    id
}

/// One worker owns each device's current notice. Finish its settings transaction
/// before starting a replacement for the same identity.
pub async fn retry_pending<F: Future<Output = ()>>(
    mut config: watch::Receiver<Arc<Config>>,
    deliver: impl Fn(String, PendingUnpair, Instant) -> F,
) {
    let slots = Semaphore::new(MAX_PARALLEL_NOTICES);
    let mut active = BTreeSet::new();
    let mut workers = FuturesUnordered::new();
    loop {
        let changes = config.clone();
        for (id, notice) in &config.borrow_and_update().pending_unpairs {
            if active.insert(id.clone()) {
                workers.push(retry_notice(changes.clone(), id.clone(), notice.clone(), &slots, &deliver));
            }
        }
        tokio::select! {
            Some(id) = workers.next(), if !workers.is_empty() => { active.remove(&id); }
            changed = config.changed() => if changed.is_err() { return; },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn notice(request: &str) -> PendingUnpair {
        PendingUnpair {
            request_id: request.into(),
            name: "Desk".into(),
            ticket: "address".into(),
            pairing_id: Some("approval".into()),
            expires_at_ms: Some(i64::MAX),
        }
    }

    #[test]
    fn only_clear_the_notice_that_was_handled() {
        let original = notice("first");
        let replacement = notice("second");
        for result in [
            Delivery::Expired,
            Delivery::Superseded,
            Delivery::Acknowledged(UnpairAck::Cleared),
            Delivery::Acknowledged(UnpairAck::NewerPairing),
        ] {
            assert!(!result.can_clear(&original, None, true));
            assert!(!result.can_clear(&original, Some(&replacement), true));
            assert!(result.can_clear(&original, Some(&original), true));
        }
        assert!(!Delivery::Superseded.can_clear(&original, Some(&original), false));
        assert!(Delivery::Acknowledged(UnpairAck::Cleared).can_clear(
            &original,
            Some(&original),
            false
        ));
    }

    fn queued(entries: &[(&str, &str)]) -> Arc<Config> {
        let mut config = paxri_config::parse("version=1").unwrap();
        for &(id, request) in entries {
            config.pending_unpairs.insert(id.into(), notice(request));
        }
        Arc::new(config)
    }

    #[tokio::test(start_paused = true)]
    async fn expired_notice_can_be_removed_while_all_network_slots_are_occupied() {
        let entries = [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4"), ("e", "5")];
        let (config, changes) = watch::channel(queued(&entries));
        let (tx, mut attempts) = mpsc::unbounded_channel();
        let worker = tokio::spawn(retry_pending(changes, move |id, _, expires| {
            let expired = Instant::now() >= expires;
            tx.send((id, expired)).unwrap();
            async move {
                if !expired {
                    std::future::pending::<()>().await;
                }
            }
        }));
        let mut sending = BTreeSet::new();
        for _ in 0..MAX_PARALLEL_NOTICES {
            let (id, expired) = attempts.recv().await.unwrap();
            assert!(!expired && sending.insert(id));
        }
        tokio::time::advance(CONFIRMATION_WINDOW).await;
        let (expired_id, expired) = attempts.recv().await.unwrap();
        assert!(expired && !sending.contains(&expired_id));
        drop(config);
        worker.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn new_notices_wake_the_worker_without_restarting_unrelated_retries() {
        let (config, changes) = watch::channel(queued(&[("desk", "first")]));
        let (tx, mut attempts) = mpsc::unbounded_channel();
        let worker = tokio::spawn(retry_pending(changes, move |_, notice, _| {
            tx.send((notice.request_id, Instant::now())).unwrap();
            std::future::ready(())
        }));
        let (first, start) = attempts.recv().await.unwrap();
        assert_eq!(first, "first");
        tokio::time::advance(Duration::from_secs(10)).await;
        config.send_replace(queued(&[("desk", "first"), ("phone", "second")]));
        assert_eq!(
            attempts.recv().await.unwrap(),
            ("second".into(), start + Duration::from_secs(10))
        );
        config.send_replace(queued(&[("desk", "first"), ("phone", "replacement")]));
        assert_eq!(
            attempts.recv().await.unwrap(),
            ("replacement".into(), start + Duration::from_secs(10))
        );
        config.send_replace(queued(&[("desk", "first")]));
        assert_eq!(
            attempts.recv().await.unwrap(),
            ("first".into(), start + RETRY_INTERVAL)
        );
        config.send_replace(queued(&[]));
        drop(config);
        worker.await.unwrap();
    }
}
