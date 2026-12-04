//! Run the sibling gateway for one outgoing operation.
use anyhow::{Context, Result, ensure};
use paxri_control::Command;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{io, time::timeout};

pub(super) async fn run(profile: Option<PathBuf>, command: paxri_args::Command) -> Result<u32> {
    use paxri_args::{Command::Pair, PairAction};
    let mut listen = None;
    let request = match command {
        Pair { action: PairAction::Listen(options) } => {
            listen = Some(options);
            Command::Status
        }
        Pair { action: PairAction::Code } => Command::Status,
        Pair { action: PairAction::Refresh } => Command::RefreshPairingCode,
        paxri_args::Command::Pair { action: paxri_args::PairAction::Join { code } } =>
            Command::JoinPairing { code },
        paxri_args::Command::Connect { peer, target } => Command::Connect { peer, target },
        paxri_args::Command::Exec {
            peer,
            script,
            argv,
            pipe: true,
        } => Command::ExecPipe {
            peer,
            invocation: crate::invocation(script, argv)?,
        },
        _ => anyhow::bail!(
            "Open the desktop app for this command. Temporary CLI gateways support pair code/listen/join/refresh, exec --pipe and connect."
        ),
    };
    let profile = paxri_client::gateway::profile_path(profile)?;
    let exe = paxri_client::gateway::gateway_exe()?;
    let issuer = matches!(request, Command::Status | Command::RefreshPairingCode);
    let mut process = tokio::process::Command::new(&exe);
    // Ctrl+C closes the CLI's pipes. Let the issuer finish any in-flight approval
    // and deliver its authenticated reply before releasing the key.
    if issuer {
        #[cfg(unix)]
        process.process_group(0);
        #[cfg(windows)]
        process.creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = process
        .arg("stdio")
        .arg("--config")
        .arg(&profile)
        .arg("--key")
        .arg(profile.with_file_name("device.key"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {}", exe.display()))?;
    let mut stream = io::join(child.stdout.take().unwrap(), child.stdin.take().unwrap());
    let tcp = matches!(request, Command::Connect { .. });
    let pairing = matches!(request, Command::JoinPairing { .. });
    let result = async move {
        if issuer {
            let exchange = async |cmd| {
                timeout(Duration::from_secs(45), paxri_control::handshake::<paxri_control::PairingStatus>(&mut stream, cmd))
                    .await.context("temporary pairing gateway timed out")?
            };
            if let Some(options) = listen {
                crate::pair_listen::run(options, exchange).await?;
            } else {
                let mut exchange = exchange;
                let status = exchange(request).await?;
                println!("{}", status.code.context("Gateway did not return an invitation")?);
            }
            return Ok(0);
        }
        if pairing {
            eprintln!("Requesting pairing. Approve on the device that issued the code.");
            // Allow startup and withdrawal in addition to the gateway's two-minute approval window.
            let alias = timeout(Duration::from_secs(180), paxri_control::handshake::<String>(&mut stream, request))
                .await.context("temporary gateway timed out waiting for pairing")??;
            println!("Paired with {alias}.");
            return Ok(0);
        }
        timeout(
            Duration::from_secs(50),
            paxri_control::handshake::<()>(&mut stream, request),
        )
        .await
        .context("temporary gateway request timed out")??;
        if tcp {
            paxri_control::bridge(stream, crate::stdio::input()?, crate::stdio::output()?).await?;
            Ok(0)
        } else {
            crate::shell::pipe_io(stream).await
        }
    }
    .await;
    // Closing both pipes also cancels a pending dial or idle remote command.
    // TCP finishes locally once both FIN frames arrive. Give the child time to
    // receive the QUIC acknowledgement before shutting down the fresh endpoint.
    let tcp_delivery = tcp && result.is_ok();
    let deadline = Duration::from_secs(if tcp_delivery || issuer { 30 } else if pairing { 15 } else { 5 });
    let status = match timeout(deadline, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            child.kill().await?;
            ensure!(!issuer || result.is_err(), "Temporary gateway timed out finishing the pairing session");
            ensure!(!tcp_delivery, "Temporary gateway timed out completing the TCP stream");
            return result;
        }
    };
    let code = result?;
    ensure!(status.success(), "Temporary gateway exited with {status}");
    Ok(code)
}
