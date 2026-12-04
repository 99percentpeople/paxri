//! Run the sibling gateway for one outgoing stream.
use anyhow::{Context, Result, ensure};
use paxri_control::Command;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{io, time::timeout};

pub(super) async fn run(profile: Option<PathBuf>, command: paxri_args::Command) -> Result<u32> {
    let request = match command {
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
            "Open the desktop app for this command. Temporary CLI gateways support exec --pipe and connect."
        ),
    };
    let profile = paxri_client::gateway::profile_path(profile)?;
    let exe = paxri_client::gateway::gateway_exe()?;
    let mut child = tokio::process::Command::new(&exe)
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
    let result = async move {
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
    let deadline = Duration::from_secs(if tcp_delivery { 30 } else { 5 });
    let status = match timeout(deadline, child.wait()).await {
        Ok(status) => status?,
        Err(_) => {
            child.kill().await?;
            ensure!(!tcp_delivery, "Temporary gateway timed out completing the TCP stream");
            return result;
        }
    };
    let code = result?;
    ensure!(status.success(), "Temporary gateway exited with {status}");
    Ok(code)
}
