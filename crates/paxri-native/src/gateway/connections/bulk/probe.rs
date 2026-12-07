//! Fixed-size application goodput samples timed by the receiver. A busy interactive
//! session also measures small independent requests on its primary during each sample.
use super::{NativeSession, RecvStream, SendStream};
use anyhow::Result;
use std::{future::Future, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{Instant, sleep},
};

const BUFFER: usize = 32 * 1024;
const WARMUP_BLOCKS: usize = 16;
const SAMPLE_BLOCKS: usize = 12;

#[derive(Debug)]
pub(super) struct Measurement {
    delivery_us: [u64; 2],
    primary_p95_us: Option<u64>,
}

impl Measurement {
    pub(super) fn prefer_to(&self, main: &Self) -> bool {
        let times = self.delivery_us.into_iter().zip(main.delivery_us);
        if times.clone().any(|(a, b)| a == 0 || b == 0) {
            return false;
        }
        // At least 25% more goodput in both windows.
        if times
            .clone()
            .all(|(a, b)| u128::from(a) * 5 < u128::from(b) * 4)
        {
            return true;
        }
        // Prefer isolation at comparable throughput if interactive P95 improves
        // by both 20 ms and 25% while the candidate carries the test traffic.
        let (Some(other), Some(primary)) = (self.primary_p95_us, main.primary_p95_us) else {
            return false;
        };
        primary.saturating_sub(other) >= 20_000
            && u128::from(other) * 4 < u128::from(primary) * 3
            && times
                .into_iter()
                .all(|(a, b)| u128::from(a) * 4 <= u128::from(b) * 5)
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

pub(super) async fn sample_client(
    tx: &mut SendStream,
    rx: &mut RecvStream,
    session: &NativeSession,
    interactive: bool,
) -> Result<[Measurement; 2]> {
    let upload = measure(session, interactive, async {
        send_sample(tx).await?;
        Ok([rx.read_u64().await?, rx.read_u64().await?])
    })
    .await?;
    let download = measure(session, interactive, receive_sample(rx)).await?;
    Ok([upload, download])
}

pub(super) async fn sample_server(tx: &mut SendStream, rx: &mut RecvStream) -> Result<()> {
    for elapsed in receive_sample(rx).await? {
        tx.write_u64(elapsed).await?;
    }
    send_sample(tx).await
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
        let main = sample([100, 100], Some(80_000));
        assert!(sample([75, 70], None).prefer_to(&main));
        assert!(!sample([70, 95], None).prefer_to(&main));
        assert!(!sample([0, 60], None).prefer_to(&main));
        assert!(sample([110, 120], Some(30_000)).prefer_to(&main));
        assert!(!sample([110, 150], Some(30_000)).prefer_to(&main));
        assert!(!sample([110, 120], Some(72_000)).prefer_to(&main));
    }
}
