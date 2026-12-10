//! Interactive issuer shared by resident IPC and a private gateway.
use anyhow::{Context, Result};
use paxri_args::PairListen;
use paxri_control::{Command, PairingPeer, PairingStatus};
use std::{collections::BTreeSet, io::Write, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    time::{Instant, sleep, sleep_until},
};

const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(750);

pub(super) async fn run(
    options: PairListen,
    mut request: impl AsyncFnMut(Command) -> Result<PairingStatus>,
) -> Result<()> {
    let mut approved = BTreeSet::new();
    let mut shown = String::new();
    let mut input = if options.auto_accept {
        None
    } else {
        Some(BufReader::new(crate::stdio::input()?).lines())
    };
    let mut prompted: Option<PairingPeer> = None;
    let mut withdrawn = false;
    let deadline = options
        .timeout
        .map(|s| Instant::now() + Duration::from_secs(u64::from(s)));
    let stop = async {
        match deadline {
            Some(end) => sleep_until(end).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(stop);
    loop {
        let status = tokio::select! {
            biased;
            _ = &mut stop => break,
            result = request(Command::Status) => result?,
        };
        let code = status.code.context(
            status
                .message
                .unwrap_or_else(|| "No pairing invitation available".into()),
        )?;
        if code != shown {
            println!("{code}");
            std::io::stdout().flush()?;
            shown = code;
        }
        if let Some(peer) = &prompted {
            if !withdrawn
                && !status
                    .incoming
                    .iter()
                    .any(|p| p.device_id == peer.device_id && p.request_id == peer.request_id)
            {
                // Consume the line for this exact prompt before showing another device.
                withdrawn = true;
                eprintln!(
                    "Request from {} is no longer pending. Press Enter to continue.",
                    peer.name
                );
            }
        } else if let Some(peer) = status.incoming.into_iter().next() {
            eprintln!(
                "Pairing request from {} ({}, {}).",
                peer.name,
                peer.platform.label(),
                peer.device_id
            );
            if input.is_some() {
                eprint!("Approve this device? [y/N] ");
                std::io::stderr().flush()?;
            }
            prompted = Some(peer);
            withdrawn = false;
        } else {
            tokio::select! {
                _ = &mut stop => break,
                _ = sleep(STATUS_POLL_INTERVAL) => continue,
            }
        }

        let accept = if let Some(input) = &mut input {
            let line = tokio::select! {
                biased;
                _ = &mut stop => break,
                result = input.next_line() => result?.context("Input closed before pairing approval")?,
                _ = sleep(STATUS_POLL_INTERVAL) => continue,
            };
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        } else {
            true
        };
        let peer = prompted.take().expect("a displayed pairing request");
        if withdrawn {
            continue;
        }
        if deadline.is_some_and(|end| Instant::now() >= end) {
            break;
        }
        // Wait for the commit. An ambiguous reply must stop this listener before it grants
        // another device access beyond the operator's limit.
        request(Command::AnswerPairing {
            device_id: peer.device_id.clone(),
            request_id: Some(peer.request_id),
            accept,
        })
        .await?;
        if accept {
            eprintln!("Paired with {}.", peer.name);
            approved.insert(peer.device_id);
            if approved.len() >= options.max_devices as usize {
                return Ok(());
            }
        } else {
            eprintln!("Declined {}.", peer.name);
        }
    }
    anyhow::bail!(
        "Pairing listener timed out ({} of {} devices approved)",
        approved.len(),
        options.max_devices
    )
}
