//! Windows may give a batch logon an elevated token even for a LeastPrivilege task.
//! The boot task invokes a protected copy of this program. Only its standard-user
//! child opens the portable binaries, node files, logs, or IPC endpoint.
use anyhow::{Context, Result, ensure};
use std::{os::windows::io::OwnedHandle, path::Path};
use windows_sys::Win32::System::Threading::DETACHED_PROCESS;
use paxri_ipc::windows_account::{Account, account, spawn_standard, wait};

pub(super) fn user_token() -> Result<Option<OwnedHandle>> {
    match account()? {
        Account::Standard => Ok(None),
        Account::Restricted(token) => Ok(Some(token)),
        Account::System => anyhow::bail!("Configure a regular account for the Windows startup task"),
    }
}

pub fn start(client: &Path, config: &Path, ipc: Option<&Path>) -> Result<u32> {
    run_client(user_token()?, client, ipc, "start", Some(config))
}

pub(super) fn run_client(
    token: Option<OwnedHandle>,
    client: &Path,
    ipc: Option<&Path>,
    action: &str,
    config: Option<&Path>,
) -> Result<u32> {
    ensure!(
        client.is_absolute() && config.is_none_or(Path::is_absolute),
        "Gateway launcher paths must be absolute"
    );
    let mut args = vec![client];
    if let Some(ipc) = ipc {
        args.extend([Path::new("--ipc"), ipc]);
    }
    args.extend([Path::new("gateway"), Path::new(action)]);
    if let Some(path) = config {
        args.extend([Path::new("--config"), path]);
    }
    let Some(token) = token else {
        use std::{
            os::windows::process::CommandExt,
            process::{Command, Stdio},
        };
        let status = Command::new(client)
            .args(&args[1..])
            .creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        return Ok(status
            .code()
            .context("Gateway launcher returned no exit status")? as u32);
    };
    wait(spawn_standard(token, client, &args, DETACHED_PROCESS)?)
}
