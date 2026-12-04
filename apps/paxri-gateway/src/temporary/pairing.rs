//! Pair from either side using a profile owned by this stdio gateway.
use std::{path::Path, sync::Arc};

use anyhow::{Context, Result, bail};
use paxri_config::{PendingUnpair, file};
use paxri_control::{Command, PairingStatus};
use paxri_native::{
    gateway::{NativeTransport, pairing::Invitation},
    identity,
};
use tokio::{
    io::{self, AsyncBufReadExt},
    sync::{Mutex, mpsc, oneshot},
};

use crate::{Gateway, SettingsFile, effective_device_name, pairing};

fn open_profile(
    path: &Path,
    key_path: &Path,
) -> Result<(
    (std::fs::File, Option<std::fs::File>),
    paxri_native::SecretKey,
    SettingsFile,
    paxri_config::Config,
)> {
    file::prepare_dir(path)?;
    let key = identity::init(key_path)?;
    let lock = super::lock_identity(key_path)?;
    if !path.try_exists()? {
        file::init(path)?;
    }
    let (text, config) = file::read_gateway(path)?;
    Ok((
        lock,
        key,
        SettingsFile {
            path: path.canonicalize()?,
            text,
        },
        config,
    ))
}

pub(super) async fn join(
    path: &Path,
    key_path: &Path,
    code: &str,
    canceled: impl Future<Output = ()>,
) -> Result<String> {
    let invite = Invitation::parse(code)?;
    let issuer = invite.ticket.endpoint_addr().id.to_string();
    let (_lock, key, file, mut config) = open_profile(path, key_path)?;
    pairing::check_join(&config, &key.public().to_string(), &issuer)?;
    let name = effective_device_name(&config);
    let request_id = pairing::random_id()?;

    // The invitation supplies the only destination. Keep the full profile for the grant.
    config.peers.clear();
    config.forwards.clear();
    config.pending_unpairs.clear();
    tokio::pin!(canceled);
    let (transport, router, mapping) = tokio::select! {
        biased;
        _ = &mut canceled => bail!("Pairing request canceled"),
        result = paxri_native::gateway::start_outgoing(key, path, Arc::new(config)) => result?,
    };
    let local = transport.contact(name);
    let (cancel, signal) = oneshot::channel();
    let join = transport.join_pairing(
        &invite,
        &local,
        &request_id,
        signal,
        async |peer| {
            let config = paxri_config::parse(&file.text).map_err(anyhow::Error::msg)?;
            let (next, _, alias) = pairing::prepare_grant(&file, &config, &peer, &request_id)?;
            Gateway::persist_file(file.path, file.text, next).await?;
            Ok(alias)
        },
        |notice| withdraw(&transport, path, &issuer, notice),
    );
    tokio::pin!(join);
    let result = tokio::select! {
        result = &mut join => result,
        _ = canceled => {
            let _ = cancel.send(());
            join.await
        }
    };
    if let Some(mapping) = mapping {
        mapping.stop().await;
    }
    router.shutdown().await?;
    result?.context("Pairing request canceled")
}

// A one-shot process exits after this attempt. Queue the withdrawal first so a
// later gateway can retry if the issuer goes offline before acknowledging it.
async fn withdraw(
    transport: &NativeTransport,
    path: &Path,
    id: &str,
    notice: PendingUnpair,
) -> Result<bool> {
    let config = file::edit_node(path, |doc, config| {
        if !config.is_paired(id) && !config.pending_unpairs.contains_key(id) {
            file::edit_pending(doc, id, &notice)?;
        }
        Ok(())
    })?;
    if config.pending_unpairs.get(id) != Some(&notice) {
        return Ok(false);
    }
    if transport.notify_unpair(id, &notice).await.is_ok() {
        file::edit_node(path, |doc, config| {
            if config.pending_unpairs.get(id) == Some(&notice) {
                file::clear_pending(doc, id);
            }
            Ok(())
        })?;
    }
    Ok(true)
}

/// The private stdio session exposes only pairing status, rotation and explicit answers.
pub(super) async fn serve_issuer(
    path: &Path,
    key_path: &Path,
    socket: impl io::AsyncRead + io::AsyncWrite + Unpin,
    first: Command,
) -> Result<()> {
    let (reader, mut writer) = io::split(socket);
    let mut reader = io::BufReader::new(reader);
    let open = async {
        let (lock, key, file, config) = open_profile(path, key_path)?;
        let config = Arc::new(config);
        let (tx, rx) = mpsc::channel(16);
        let (transport, router, mapping) =
            paxri_native::gateway::start_pairing(key, path, config.clone(), tx).await?;
        let gateway = Arc::new(Mutex::new(Gateway::new(
            transport, file, config, false, false,
        )));
        Ok::<_, anyhow::Error>((lock, gateway, rx, router, mapping))
    };
    let (_lock, gateway, mut incoming, router, mapping) = match open.await {
        Ok(state) => state,
        Err(e) => return paxri_control::respond::<PairingStatus>(&mut writer, Err(e)).await,
    };
    let receiver = gateway.clone();
    let worker = tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            Gateway::receive_pair_request(&receiver, request).await;
        }
    });
    let session = async {
        let mut command = first;
        loop {
            let mut disconnected = false;
            let closed = async {
                // Leave a pipelined command buffered for the next exchange.
                if matches!(reader.fill_buf().await, Ok(buf) if !buf.is_empty()) {
                    std::future::pending::<()>().await;
                }
                disconnected = true;
            };
            let result = issuer_request(&gateway, command, closed).await;
            if disconnected {
                break;
            }
            paxri_control::respond(&mut writer, result).await?;
            if reader.fill_buf().await?.is_empty() {
                break;
            }
            command = paxri_control::receive_request(&mut reader).await?.command;
        }
        Ok(())
    };
    let result = session.await;
    // Release undecided requests before draining the replies already handed to QUIC.
    gateway.lock().await.pairing = Default::default();
    if let Some(mapping) = mapping {
        mapping.stop().await;
    }
    router.shutdown().await?;
    worker.await?;
    result
}

async fn issuer_request(
    gateway: &Mutex<Gateway>, command: Command, closed: impl Future<Output = ()>,
) -> Result<PairingStatus> {
    let refresh = matches!(command, Command::RefreshPairingCode);
    match command {
        Command::Status | Command::RefreshPairingCode => {}
        Command::AnswerPairing {
            device_id,
            request_id: Some(request),
            accept,
        } => {
            Gateway::answer_pairing(gateway, &device_id, Some(&request), accept).await?;
        }
        _ => bail!("Expected a pairing status, refresh or request-specific answer"),
    }
    Gateway::ensure_invitation_with(gateway, refresh, async move |transport, direct_only| {
        tokio::select! {
            biased;
            _ = closed => bail!("Pairing listener disconnected"),
            result = transport.initial_pairing_ticket(direct_only) => result,
        }
    }).await?;
    let mut g = gateway.lock().await;
    let config = g.config.clone();
    Ok(g.pairing.status(&config))
}
