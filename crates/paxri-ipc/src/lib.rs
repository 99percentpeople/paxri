//! Desktop local IPC transports and discovery for the paxri control protocol.
use anyhow::{Result, ensure};
use interprocess::local_socket::{
    ListenerOptions, Name,
    tokio::{Listener, Stream, prelude::*},
};
use paxri_control::{ControlStream, Endpoint, StreamAcceptor, StreamConnector};
use std::path::{Path, PathBuf};

pub mod fifo;
#[cfg(unix)]
pub mod shell;
#[cfg(any(target_os = "android", all(test, unix)))]
pub mod termux;
#[cfg(windows)]
pub mod windows_account;
mod multiplex;
#[cfg(unix)]
mod shared_fifo;
pub mod ssh_agent;
pub use multiplex::{pipe_client, pipe_server};

/// Report only the calling process's privileges. The gateway may use a different account.
pub fn process_elevated() -> std::io::Result<bool> {
    #[cfg(windows)]
    return windows_account::process_elevated();
    #[cfg(unix)]
    return Ok(rustix::process::geteuid().is_root());
}

pub fn ipc_from_env() -> Option<PathBuf> {
    std::env::var_os("PAXRI_IPC").map(PathBuf::from)
}

pub fn default_address() -> PathBuf {
    if let Some(address) = ipc_from_env() {
        return address;
    }
    #[cfg(windows)]
    return PathBuf::from("paxri-gateway");
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        let system = Path::new("/run/paxri/gateway.sock");
        #[cfg(target_os = "macos")]
        let system = Path::new("/Library/Application Support/paxri/run/gateway.sock");
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if system.exists() {
            return system.into();
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR").or_else(|| std::env::var_os("HOME"));
        base.map(PathBuf::from)
            .unwrap_or_default()
            .join(".paxri/gateway.sock")
    }
}

fn socket_name(path: &Path) -> Result<Name<'_>> {
    #[cfg(unix)]
    return Ok(path.to_fs_name::<interprocess::local_socket::GenericFilePath>()?);
    #[cfg(windows)]
    {
        ensure!(
            path.components().count() == 1 && !path.as_os_str().is_empty(),
            "use a local pipe name"
        );
        Ok(path
            .as_os_str()
            .to_ns_name::<interprocess::local_socket::GenericNamespaced>()?)
    }
}

/// Connect to a local socket or named pipe without starting a gateway request.
async fn connect_local(path: &Path) -> Result<Stream> {
    Ok(Stream::connect(socket_name(path)?).await?)
}

#[cfg(unix)]
async fn claim_address(path: &Path) -> Result<std::fs::File> {
    use anyhow::Context;
    use std::{
        fs,
        io::ErrorKind,
        os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt},
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .context("IPC requires a dedicated directory")?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)?;
    let meta = fs::symlink_metadata(parent)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == rustix::process::geteuid().as_raw()
            && meta.mode() & 0o027 == 0,
        "IPC directory must be owned by the current account with mode 0700 or 0750: {}",
        parent.display()
    );
    let mut lock_name = path.as_os_str().to_owned();
    lock_name.push(".lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_name)?;
    lock.try_lock()
        .context("another process owns this IPC address")?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => shared_fifo::remove_stale(path)?,
        Ok(meta) if meta.file_type().is_socket() => {
            match tokio::time::timeout(
                std::time::Duration::from_secs(1),
                tokio::net::UnixStream::connect(path),
            )
            .await?
            {
                Ok(_) => anyhow::bail!("IPC address already has a listener"),
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => fs::remove_file(path)?,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(_) => anyhow::bail!("IPC path is occupied by a non-IPC file"),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(lock)
}

/// A shared management address remains discoverable when its transport changes.
pub async fn connect_shared(path: &Path) -> Result<ControlStream> {
    #[cfg(unix)]
    if std::fs::metadata(path)?.is_dir() {
        return shared_fifo::connect(path).await;
    }
    Ok(Box::new(connect_local(path).await?))
}

/// Rediscover the transport on each open so clients can survive a gateway restart
/// that changes the transport at the same address.
struct SharedAddress(PathBuf);

impl std::fmt::Display for SharedAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.display().fmt(f)
    }
}

#[async_trait::async_trait]
impl StreamConnector for SharedAddress {
    async fn open_stream(&self) -> Result<ControlStream> {
        connect_shared(&self.0).await
    }

    fn address(&self) -> Option<&Path> {
        Some(&self.0)
    }
}

pub fn shared_endpoint(path: impl Into<PathBuf>) -> Endpoint {
    Endpoint::new(SharedAddress(path.into()))
}

pub fn default_endpoint() -> Endpoint {
    shared_endpoint(default_address())
}

pub async fn bind_shared(
    path: &Path,
    transport: paxri_config::startup::IpcTransport,
) -> Result<Box<dyn StreamAcceptor>> {
    #[cfg(unix)]
    if transport == paxri_config::startup::IpcTransport::Fifo {
        let lock = claim_address(path).await?;
        return Ok(Box::new(shared_fifo::Listener::bind(path, lock)?));
    }
    #[cfg(windows)]
    let _ = transport; // Both selections use the native multi-client named pipe.
    Ok(Box::new(ControlListener::bind(path).await?))
}

#[async_trait::async_trait]
impl StreamAcceptor for ControlListener {
    async fn accept_stream(&mut self) -> Result<Option<ControlStream>> {
        Ok(Some(Box::new(self.accept().await?)))
    }
}

struct ControlListener {
    listener: Listener,
    // Keep the advisory lock until after the listener has unlinked its socket.
    #[cfg(unix)]
    _lock: std::fs::File,
}

impl ControlListener {
    async fn bind(path: &Path) -> Result<Self> {
        let options = ListenerOptions::new().name(socket_name(path)?);
        #[cfg(unix)]
        {
            use std::{fs, os::unix::fs::PermissionsExt};
            let lock = claim_address(path).await?;
            let listener = options.create_tokio()?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
            Ok(Self {
                listener,
                _lock: lock,
            })
        }
        #[cfg(windows)]
        {
            use interprocess::os::windows::{
                local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor,
            };
            let acl = SecurityDescriptor::deserialize(widestring::u16cstr!(
                "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)"
            ))?;
            Ok(Self {
                listener: options.security_descriptor(acl).create_tokio()?,
            })
        }
    }

    async fn accept(&self) -> Result<Stream> {
        Ok(self.listener.accept().await?)
    }
}
