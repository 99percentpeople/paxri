//! Own a full gateway for the duration of one CLI operation.
use anyhow::{Result, bail};
use paxri_args::{Command, PairAction};
use paxri_client::gateway::PrivateGateway;
use std::path::PathBuf;

pub(super) async fn run(profile: Option<PathBuf>, command: Command) -> Result<u32> {
    match command {
        Command::Gateway { .. }
        | Command::Config { .. }
        | Command::Identity { .. }
        | Command::Probe { .. } => bail!("--oneshot applies to commands that use gateway IPC"),
        #[cfg(windows)]
        Command::BootGateway { .. } => bail!("--oneshot cannot launch a boot task"),
        _ => {}
    }
    if let Command::Pair {
        action: PairAction::Join { code },
    } = &command
    {
        paxri_config::peer_id::invitation_parts(code)?;
    }
    let child = PrivateGateway::start(profile).await?;
    let result = match command {
        Command::Pair {
            action: PairAction::Join { code },
        } => join(&child.endpoint, code).await,
        Command::Pair { action } => super::management::pair(action, &child.endpoint, true).await.map(|()| 0),
        Command::Connect { peer, target } => super::connect_stdio(&child.endpoint, peer, target, true).await.map(|()| 0),
        command => super::run_connected(command, child.endpoint.clone(), None).await,
    };
    let stopped = child.stop().await;
    let code = result?;
    stopped?;
    Ok(code)
}

// Resident clients can leave a join pending. A command-owned child must wait
// until both approval and the local profile write have finished.
async fn join(ipc: &paxri_control::Endpoint, code: String) -> Result<u32> {
    eprintln!("Requesting pairing. Approve on the device that issued the code.");
    let alias = paxri_control::join_pairing_and_wait(ipc, code).await?;
    println!("Paired with {alias}.");
    Ok(0)
}
