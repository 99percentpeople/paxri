//! Lifetime of GUI-owned gateways and the single-request stdio entry point.
mod pairing;

use anyhow::{Context, Result, bail, ensure};
use paxri_config::startup::Startup;
use paxri_control::Command;
use paxri_core::Transport;
use std::{fs::File, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{self, AsyncReadExt},
    sync::watch,
};

const BUSY_KEY: &str =
    "Another gateway is using this device key. Use its IPC address or a separate profile.";

pub(super) fn lock_identity(key: &Path) -> Result<(File, Option<File>)> {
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
        // A Windows lock also blocks reads. Lock one byte beyond the 32-byte key
        // so identity inspection keeps working. Closing the handle releases it.
        let mut range = OVERLAPPED::default();
        range.Anonymous.Anonymous.Offset = 32;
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
        self.startup == Startup::Temporary && self.owners == 0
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
    loop {
        match owners.wait_for(Lifetime::should_stop).await {
            Ok(state) if !state.had_owner => {}
            _ => return,
        }
        // The GUI discovers the IPC address before opening its ownership connection.
        // Bound this interval in case the launcher exits before subscribing.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(35)) => {
                if owners.borrow().should_stop() { return; }
            },
            result = owners.changed() => if result.is_err() { return; },
        }
    }
}

pub(super) async fn serve(config: &Path, key: &Path) -> Result<()> {
    let mut socket = io::join(io::stdin(), io::stdout());
    let request = match paxri_control::receive_request(&mut socket).await {
        Ok(request) => request.command,
        Err(error) => return paxri_control::respond::<()>(&mut socket, Err(error)).await,
    };
    if matches!(request, Command::Status | Command::RefreshPairingCode) {
        return pairing::serve_issuer(config, key, socket, request).await;
    }
    if let Command::JoinPairing { code } = request {
        let canceled = async {
            tokio::select! { _ = socket.read_u8() => {}, Ok(()) = crate::signal() => {} }
        };
        let result = pairing::join(config, key, &code, canceled).await;
        return paxri_control::respond(&mut socket, result).await;
    }
    let tcp = matches!(request, Command::Connect { .. });
    let open = async {
        let selector = match &request {
            Command::ExecPipe { peer, .. } | Command::Connect { peer, .. } => peer,
            _ => bail!("Temporary gateway supports pair code/listen/join/refresh, exec --pipe and connect"),
        };
        let lock = lock_identity(key)?;
        let (_, mut profile) = paxri_config::file::read_gateway(config)?;
        let (name, peer) = profile.resolve_peer(selector)?;
        if !tcp {
            ensure!(
                peer.capabilities.is_none_or(|caps| caps.exec),
                "{name} does not host command execution"
            );
        }
        let name = name.clone();
        profile.peers.retain(|alias, _| alias == &name);
        profile.forwards.clear();
        profile.pending_unpairs.clear();
        let key = paxri_native::identity::load(key)?;
        let (transport, router, mapping) =
            paxri_native::gateway::start_outgoing(key, config, Arc::new(profile)).await?;
        Ok((lock, name, transport, router, mapping))
    };
    let result = tokio::select! {
        result = open => result,
        _ = socket.read_u8() => return Ok(()),
    };
    let (_lock, name, transport, router, mapping) = match result {
        Ok(opened) => opened,
        Err(error) => return paxri_control::respond::<()>(&mut socket, Err(error)).await,
    };
    let result = serve_stream(socket, &transport, &name, request).await;
    if let Some(mapping) = mapping {
        mapping.stop().await;
    }
    router.shutdown().await?;
    result
}

async fn serve_stream(
    mut socket: impl io::AsyncRead + io::AsyncWrite + Unpin,
    transport: &paxri_native::gateway::NativeTransport,
    name: &str,
    request: Command,
) -> Result<()> {
    let tcp = matches!(request, Command::Connect { .. });
    let dial = async {
        match request {
            Command::Connect { target, .. } => paxri_core::open_tcp(transport, name, &target).await,
            Command::ExecPipe { invocation, .. } => {
                paxri_terminal::open(transport.session(name).await?, None, invocation).await
            }
            _ => unreachable!(),
        }
    };
    let mut stream = tokio::select! {
        result = dial => match result {
            Ok(stream) => stream,
            Err(error) => return paxri_control::respond::<()>(&mut socket, Err(error)).await,
        },
        _ = socket.read_u8() => return Ok(()),
    };
    paxri_control::respond(&mut socket, Ok(())).await?;
    let (mut recv, mut send) = io::split(&mut stream);
    if tcp {
        paxri_control::bridge(socket, recv, send).await?;
        stream.wait_for_delivery().await
    } else {
        let (mut input, mut output) = io::split(socket);
        tokio::select! {
            result = io::copy(&mut input, &mut send) => result,
            result = io::copy(&mut recv, &mut output) => result,
        }
        .map(|_| ())
        .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn abandoned_launch_releases_gateway() {
        let (_tx, rx) = watch::channel(Lifetime::new(Startup::Temporary));
        let monitor = tokio::spawn(last_desktop_closed(rx));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(34)).await;
        assert!(!monitor.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        monitor.await.unwrap();
    }
}
