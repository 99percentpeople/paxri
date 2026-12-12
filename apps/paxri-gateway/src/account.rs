use anyhow::Result;

#[cfg(unix)]
pub(crate) mod unix;

pub(super) fn can_launch() -> bool {
    #[cfg(unix)]
    if unix::can_launch() {
        return true;
    }
    is_standard_user().unwrap_or(false)
}

#[cfg(unix)]
pub(super) fn is_standard_user() -> Result<bool> {
    Ok(!rustix::process::geteuid().is_root())
}

#[cfg(windows)]
pub(super) fn is_standard_user() -> Result<bool> {
    use paxri_ipc::windows_account::{Account, account};
    Ok(matches!(account()?, Account::Standard))
}

/// Re-enter before opening a profile or probing the user's shell and PATH. The
/// service supervisor stays registered with SCM and owns the worker lifetime.
#[cfg(windows)]
pub(super) fn standard_worker() -> Result<Option<std::os::windows::io::OwnedHandle>> {
    use paxri_ipc::windows_account::{Account, account, spawn_standard};
    use std::path::{Path, PathBuf};
    let token = match account()? {
        Account::Standard => return Ok(None),
        Account::System => {
            log::warn!("Configure a regular Windows service account to enable commands and files.");
            return Ok(None);
        }
        Account::Restricted(token) => token,
    };
    let executable = std::env::current_exe()?;
    let mut args = vec![executable.clone()];
    args.extend(
        std::env::args_os()
            .skip(1)
            .filter(|arg| arg != "--windows-service")
            .map(PathBuf::from),
    );
    let args = args.iter().map(PathBuf::as_path).collect::<Vec<&Path>>();
    Ok(Some(spawn_standard(token, &executable, &args, 0)?))
}
