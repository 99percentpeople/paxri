//! Fixed-size application goodput samples timed by the receiver. A busy interactive
//! session also measures small independent requests on its primary during each sample.
use super::{NativeSession, RecvStream, SendStream};
use anyhow::{Result, bail};
use std::{future::Future, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, sleep},
};

const BUFFER: usize = 32 * 1024;
const WARMUP_BLOCKS: usize = 16;
const SAMPLE_BLOCKS: usize = 12;
pub(super) const SAMPLE_BYTES: u64 = (SAMPLE_BLOCKS * BUFFER) as u64;
/// Minimum candidate goodput (~4 Mbps) required to qualify as an overflow path.
const MIN_OVERFLOW_BPS: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(in super::super) enum DirectionRole {
    None = 0,
    Overflow = 1,
    Faster = 2,
}

impl DirectionRole {
    pub(super) fn from_bits(bits: u8) -> Result<Self> {
        match bits {
            0 => Ok(Self::None),
            1 => Ok(Self::Overflow),
            2 => Ok(Self::Faster),
            other => bail!("invalid auxiliary direction role {other}"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Measurement {
    pub(super) delivery_us: [u64; 2],
    pub(super) primary_p95_us: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Baseline {
    /// Measured by sampling primary with the same fixed-size probe windows.
    Sampled(Measurement),
    /// Derived from live saturated primary traffic without probing primary.
    Observed {
        goodput_bps: u64,
        primary_p95_us: Option<u64>,
    },
}

fn window_bps(elapsed_us: u64) -> u64 {
    if elapsed_us == 0 {
        return 0;
    }
    ((u128::from(SAMPLE_BYTES) * 1_000_000) / u128::from(elapsed_us)) as u64
}

impl Measurement {
    #[cfg(test)]
    pub(super) fn prefer_to(&self, main: &Self) -> bool {
        self.classify(Baseline::Sampled(*main)) == DirectionRole::Faster
    }

    pub(super) fn min_goodput_bps(&self) -> u64 {
        window_bps(self.delivery_us[0]).min(window_bps(self.delivery_us[1]))
    }

    pub(super) fn classify(&self, baseline: Baseline) -> DirectionRole {
        if self.delivery_us.into_iter().any(|us| us == 0) {
            return DirectionRole::None;
        }
        let cand_bps = [
            window_bps(self.delivery_us[0]),
            window_bps(self.delivery_us[1]),
        ];
        match baseline {
            Baseline::Sampled(main) => {
                let times = self.delivery_us.into_iter().zip(main.delivery_us);
                if times.clone().any(|(_, b)| b == 0) {
                    return DirectionRole::None;
                }
                // At least 25% more goodput in both windows.
                if times
                    .clone()
                    .all(|(a, b)| u128::from(a) * 5 < u128::from(b) * 4)
                {
                    return DirectionRole::Faster;
                }
                // Prefer isolation at comparable throughput if interactive P95 improves
                // by both 20 ms and 25% while the candidate carries the test traffic.
                if let (Some(other), Some(primary)) = (self.primary_p95_us, main.primary_p95_us)
                    && primary.saturating_sub(other) >= 20_000
                    && u128::from(other) * 4 < u128::from(primary) * 3
                    && times
                        .clone()
                        .all(|(a, b)| u128::from(a) * 4 <= u128::from(b) * 5)
                {
                    return DirectionRole::Faster;
                }
                // Otherwise allow overflow offload only if the candidate sustains at least
                // 50% of primary throughput and meets the minimum usable floor.
                if times.into_iter().all(|(a, b)| u128::from(a) <= u128::from(b) * 2)
                    && cand_bps.into_iter().min().unwrap_or(0) >= MIN_OVERFLOW_BPS
                {
                    return DirectionRole::Overflow;
                }
                DirectionRole::None
            }
            Baseline::Observed {
                goodput_bps,
                primary_p95_us,
            } => {
                if goodput_bps == 0 {
                    return DirectionRole::None;
                }
                if cand_bps
                    .into_iter()
                    .all(|c| u128::from(c) * 4 > u128::from(goodput_bps) * 5)
                {
                    return DirectionRole::Faster;
                }
                if let (Some(other), Some(primary)) = (self.primary_p95_us, primary_p95_us)
                    && primary.saturating_sub(other) >= 20_000
                    && u128::from(other) * 4 < u128::from(primary) * 3
                    && cand_bps
                        .into_iter()
                        .all(|c| u128::from(c) * 5 >= u128::from(goodput_bps) * 4)
                {
                    return DirectionRole::Faster;
                }
                if cand_bps
                    .into_iter()
                    .all(|c| u128::from(c) * 2 >= u128::from(goodput_bps))
                    && cand_bps.into_iter().min().unwrap_or(0) >= MIN_OVERFLOW_BPS
                {
                    return DirectionRole::Overflow;
                }
                DirectionRole::None
            }
        }
    }
}

/// Reject an `Overflow` promotion unless primary remained actively pressured during the
/// candidate sample and aggregate throughput increased by at least 15%. This guarantees
/// shared physical bottlenecks (such as IPv4 and IPv6 on one NIC, or two LAN adapters
/// sharing one WAN uplink) can never qualify as `Overflow`.
pub(super) fn veto_shared_bottleneck(
    role: DirectionRole,
    baseline_up_bps: u64,
    primary_during_bps: u64,
    cand_up_bps: u64,
    primary_still_pressured: bool,
) -> DirectionRole {
    if role != DirectionRole::Overflow || baseline_up_bps == 0 {
        return role;
    }
    if !primary_still_pressured {
        return DirectionRole::None;
    }
    let aggregate = u128::from(primary_during_bps).saturating_add(u128::from(cand_up_bps));
    if aggregate * 100 >= u128::from(baseline_up_bps) * 115 {
        DirectionRole::Overflow
    } else {
        DirectionRole::None
    }
}

async fn measure(
    session: &NativeSession,
    interactive: bool,
    data: impl Future<Output = Result<[u64; 2]>>,
) -> Result<Measurement> {
    let mut pings = Vec::new();
    let samples = if interactive {
        let mut data = std::pin::pin!(data);
        let echo = async {
            for _ in 0..12 {
                let start = Instant::now();
                if !paxri_core::probe_service(session.open_on_with_priority(
                    &session.conn,
                    paxri_core::StreamKind::Services,
                    None,
                    super::super::CONTROL_PRIORITY,
                ))
                .await
                {
                    break;
                }
                pings.push(start.elapsed().as_micros() as u64);
                sleep(Duration::from_millis(20)).await;
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            biased;
            result = &mut data => result?,
            _ = echo => unreachable!(),
        }
    } else {
        data.await?
    };
    let primary_p95_us = (pings.len() >= 3).then(|| {
        pings.sort_unstable();
        pings[(pings.len() * 95).div_ceil(100) - 1]
    });
    Ok(Measurement {
        delivery_us: samples,
        primary_p95_us,
    })
}

async fn send_sample(tx: &mut SendStream) -> Result<()> {
    tx.set_priority(-2)?;
    const BYTES: [u8; BUFFER] = [0; BUFFER];
    for _ in 0..WARMUP_BLOCKS + 2 * SAMPLE_BLOCKS {
        tx.write_all(&BYTES).await?;
    }
    Ok(())
}

async fn receive_sample(rx: &mut RecvStream) -> Result<[u64; 2]> {
    let mut bytes = vec![0; BUFFER];
    for _ in 0..WARMUP_BLOCKS {
        rx.read_exact(&mut bytes).await?;
    }
    let mut samples = [0; 2];
    for elapsed in &mut samples {
        let start = Instant::now();
        for _ in 0..SAMPLE_BLOCKS {
            rx.read_exact(&mut bytes).await?;
        }
        *elapsed = start.elapsed().as_micros().max(1) as u64;
    }
    Ok(samples)
}

pub(super) async fn sample_client_directional(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    session: &NativeSession,
    interactive: bool,
    upload: bool,
    download: bool,
) -> Result<[Option<Measurement>; 2]> {
    let up = if upload {
        Some(
            measure(session, interactive, async {
                send_sample(tx).await?;
                Ok([rx.read_u64().await?, rx.read_u64().await?])
            })
            .await?,
        )
    } else {
        None
    };
    let down = if download {
        Some(measure(session, interactive, receive_sample(rx)).await?)
    } else {
        None
    };
    Ok([up, down])
}

pub(super) async fn sample_server_directional(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    upload: bool,
    download: bool,
) -> Result<()> {
    if upload {
        for elapsed in receive_sample(rx).await? {
            tx.write_u64(elapsed).await?;
        }
    }
    if download {
        send_sample(tx).await?;
    }
    Ok(())
}

pub(super) async fn sample_server(tx: &mut SendStream, rx: &mut RecvStream) -> Result<()> {
    sample_server_directional(tx, rx, true, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promotion_needs_repeated_goodput_or_measured_interactive_relief() {
        let sample = |delivery_us, primary_p95_us| Measurement {
            delivery_us,
            primary_p95_us,
        };
        // ~20 Mbps primary => 384 KiB takes ~157_286 us.
        let main = sample([157_000, 157_000], Some(80_000));
        assert!(sample([115_000, 110_000], None).prefer_to(&main));
        assert!(!sample([110_000, 145_000], None).prefer_to(&main));
        assert!(!sample([0, 90_000], None).prefer_to(&main));
        assert!(sample([170_000, 185_000], Some(30_000)).prefer_to(&main));
        assert!(!sample([170_000, 220_000], Some(30_000)).prefer_to(&main));
        assert!(!sample([170_000, 185_000], Some(72_000)).prefer_to(&main));
    }

    #[test]
    fn observed_and_sampled_baselines_classify_faster_overflow_and_none() {
        let us_for_bps = |bps: u64| ((u128::from(SAMPLE_BYTES) * 1_000_000) / u128::from(bps)) as u64;
        let m = |bps| Measurement {
            delivery_us: [us_for_bps(bps), us_for_bps(bps)],
            primary_p95_us: None,
        };

        let baseline = Baseline::Observed {
            goodput_bps: 2_500_000, // ~20 Mbps
            primary_p95_us: None,
        };
        // 150 Mbps alternate -> Faster
        assert_eq!(m(18_000_000).classify(baseline), DirectionRole::Faster);
        // 16 Mbps alternate (~64% of 20 Mbps, > 4 Mbps floor) -> Overflow
        assert_eq!(m(2_000_000).classify(baseline), DirectionRole::Overflow);
        // 8 Mbps alternate (40% of 20 Mbps) -> None (too slow)
        assert_eq!(m(1_000_000).classify(baseline), DirectionRole::None);
        // Below minimum usable overflow floor (~2 Mbps on a 3 Mbps primary) -> None
        let slow_baseline = Baseline::Observed {
            goodput_bps: 400_000,
            primary_p95_us: None,
        };
        assert_eq!(m(300_000).classify(slow_baseline), DirectionRole::None);
    }

    #[test]
    fn shared_bottleneck_veto_rejects_cannibalizing_overflow_and_keeps_independent_links() {
        // Shared 20 Mbps cable: primary drops 20 -> 10 while candidate gets 10 (sum 20 < 23).
        assert_eq!(
            veto_shared_bottleneck(DirectionRole::Overflow, 2_500_000, 1_250_000, 1_250_000, true),
            DirectionRole::None
        );
        // Independent 20 + 16 Mbps links: primary stays ~20 while candidate gets ~16 (sum 36 >= 23).
        assert_eq!(
            veto_shared_bottleneck(DirectionRole::Overflow, 2_500_000, 2_400_000, 2_000_000, true),
            DirectionRole::Overflow
        );
        // Without concurrent primary pressure we cannot prove independence from a shared cable.
        assert_eq!(
            veto_shared_bottleneck(DirectionRole::Overflow, 2_500_000, 100_000, 2_000_000, false),
            DirectionRole::None
        );
        // A Faster path (>125% alone) is never vetoed by primary slowdown.
        assert_eq!(
            veto_shared_bottleneck(DirectionRole::Faster, 2_500_000, 1_000_000, 4_000_000, true),
            DirectionRole::Faster
        );
    }
}
