//! Device key ownership and socket lifetime for older desktop clients.
use anyhow::{Context, Result};
use paxri_config::startup::Startup;
use std::{fs::File, path::Path};
use tokio::sync::watch;

const BUSY_KEY: &str =
    "Another gateway is using this device key. Use its IPC address or a separate profile.";

fn lock_identity(key: &Path) -> Result<(File, Option<File>)> {
    let file = File::open(key).with_context(|| format!("open device key {}", key.display()))?;
    #[cfg(unix)]
    file.try_lock().context(BUSY_KEY)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{
            Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx},
            System::IO::OVERLAPPED,
        };
        // A Windows lock also blocks reads. Lock one byte beyond the key file
        // so identity inspection keeps working. Closing the handle releases it.
        let mut range = OVERLAPPED::default();
        range.Anonymous.Anonymous.Offset = file.metadata()?.len().try_into().context("device key too large")?;
        let flags = LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY;
        if unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut range) } == 0 {
            return Err(std::io::Error::last_os_error()).context(BUSY_KEY);
        }
    }
    // Older per-user gateways only lock this sidecar. An externally provisioned
    // key may live in a read-only directory. Its key-file lock still applies.
    let mut name = key.as_os_str().to_owned();
    name.push(".gateway.lock");
    let sidecar = match File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&name)
    {
        Ok(file) => Some(file),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            match File::open(&name) {
                Ok(file) => Some(file),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(lock) = &sidecar {
        lock.try_lock().context(BUSY_KEY)?;
    }
    Ok((file, sidecar))
}

pub(super) async fn acquire_identity(key: &Path, private: bool) -> Result<(File, Option<File>)> {
    // With independent log handles a killed CLI's caller can start its next
    // command before the old gateway finishes withdrawing and closing QUIC.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match lock_identity(key) {
            Err(error) if private && lock_busy(&error) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}

fn lock_busy(error: &anyhow::Error) -> bool {
    #[cfg(windows)]
    if error.downcast_ref::<std::io::Error>().and_then(|e| e.raw_os_error())
        == Some(windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32) { return true; }
    matches!(error.downcast_ref::<std::fs::TryLockError>(), Some(std::fs::TryLockError::WouldBlock))
}

#[derive(Clone, Copy)]
pub(super) struct Lifetime {
    startup: Startup,
    owners: usize,
    had_owner: bool,
}

impl Lifetime {
    pub(super) fn new(startup: Startup) -> Self {
        Self {
            startup,
            owners: 0,
            had_owner: false,
        }
    }

    pub(super) fn set_startup(&mut self, mode: Startup) -> bool {
        if self.startup == mode {
            return false;
        }
        self.startup = mode;
        if mode == Startup::Temporary && self.owners == 0 {
            // Allow the client selecting this policy to finish its request and attach.
            self.had_owner = false;
        }
        true
    }

    fn should_stop(&self) -> bool {
        self.startup == Startup::Temporary && self.had_owner && self.owners == 0
    }
}

pub(super) struct Desktop(watch::Sender<Lifetime>);

impl Desktop {
    pub(super) fn attach(owner: watch::Sender<Lifetime>) -> Self {
        owner.send_modify(|s| {
            s.owners += 1;
            s.had_owner = true;
        });
        Self(owner)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.0.send_modify(|s| s.owners -= 1);
    }
}

pub(super) async fn last_desktop_closed(mut owners: watch::Receiver<Lifetime>) {
    // Current clients own private gateway children. Only an explicit legacy desktop
    // subscription can acquire lifetime ownership of a socket gateway.
    let _ = owners.wait_for(Lifetime::should_stop).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn desktop_exit_follows_current_policy_and_last_owner() {
        let (tx, rx) = watch::channel(Lifetime::new(Startup::Gui));
        let monitor = tokio::spawn(last_desktop_closed(rx));
        let first = Desktop::attach(tx.clone());
        let second = Desktop::attach(tx.clone());
        tx.send_modify(|state| {
            state.set_startup(Startup::Temporary);
        });
        drop(first);
        tokio::task::yield_now().await;
        assert!(!monitor.is_finished());
        tx.send_modify(|state| {
            state.set_startup(Startup::Gui);
        });
        drop(second);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(!monitor.is_finished());
        let last = Desktop::attach(tx.clone());
        tx.send_modify(|state| {
            state.set_startup(Startup::Temporary);
        });
        drop(last);
        monitor.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_socket_gateway_stays_up_until_an_owner_attaches() {
        let (tx, rx) = watch::channel(Lifetime::new(Startup::Temporary));
        let monitor = tokio::spawn(last_desktop_closed(rx));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(!monitor.is_finished());
        drop(Desktop::attach(tx));
        monitor.await.unwrap();
    }
}
