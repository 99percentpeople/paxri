//! A CLI command or desktop owns this child and its private control connection.
use super::{Action, gateway_exe, profile_path};
use anyhow::{Context, Result, ensure};
use paxri_config::{file, startup::Startup};
use paxri_control::{Endpoint, Status};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Child, sync::oneshot, time::timeout};

pub struct PrivateGateway {
    pub endpoint: Endpoint,
    close: oneshot::Sender<()>,
    child: Child,
}

impl PrivateGateway {
    pub async fn start(config: Option<PathBuf>) -> Result<Self> {
        let profile = profile_path(config)?;
        let exe = gateway_exe()?;
        let mut command = tokio::process::Command::new(&exe);
        // The owner closes the pipes on Ctrl+C. Give the child time to withdraw
        // a pending pairing or deliver an approval before releasing its key.
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let listener = paxri_ipc::fifo::Listener::bind().await?;
        file::prepare_dir(&profile)?;
        let log_path = profile.with_file_name("gateway.log");
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("open {}", log_path.display()))?;
        let mut child = command
            .arg("--fifo")
            .arg(listener.path())
            .arg("--user-managed")
            .arg("--config")
            .arg(&profile)
            .arg("--key")
            .arg(profile.with_file_name("device.key"))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start {}", exe.display()))?;
        let startup = async {
            let mut io = tokio::select! {
                biased;
                io = listener.accept() => io?,
                exit = child.wait() => anyhow::bail!("gateway exited ({}). See {}", exit?, log_path.display()),
            };
            paxri_control::read_ack(&mut io).await?;
            Ok::<_, anyhow::Error>(io)
        };
        let io = timeout(Duration::from_secs(45), startup)
            .await
            .context("private gateway startup timed out")??;
        let (connector, close) = paxri_ipc::pipe_client(io);
        let endpoint = Endpoint::new(connector)
            .with_status_timeout_floor(Duration::from_secs(30))
            .with_legacy_delivery_ack();
        Ok(Self {
            endpoint,
            close,
            child,
        })
    }

    pub async fn stop(mut self) -> Result<()> {
        let _ = self.close.send(());
        let status = timeout(Duration::from_secs(35), self.child.wait())
            .await
            .context("private gateway shutdown timed out")??;
        ensure!(status.success(), "private gateway exited with {status}");
        Ok(())
    }
}

/// Serializes desktop lifecycle actions. Other processes can only discover
/// gateways that the desktop starts with a shared listener.
#[derive(Default)]
pub struct DesktopGateway {
    child: Option<PrivateGateway>,
}

impl DesktopGateway {
    async fn start_private(&mut self, config: Option<PathBuf>) -> Result<Option<Status>> {
        if self.child.is_none() {
            self.child = Some(PrivateGateway::start(config).await?);
        }
        let child = self.child.as_ref().expect("running private gateway");
        Ok(Some(
            paxri_control::request(&child.endpoint, paxri_control::Command::Status).await?,
        ))
    }

    pub async fn stop_private(&mut self) -> Result<()> {
        if let Some(child) = self.child.take() {
            child.stop().await?;
        }
        Ok(())
    }

    pub async fn set_device_name(
        &self, ipc: Option<&Path>, config: Option<&Path>, name: Option<String>,
    ) -> Result<Option<Status>> {
        if let Some(child) = &self.child {
            return paxri_control::request(&child.endpoint, paxri_control::Command::SetDeviceName { name }).await.map(Some);
        }
        super::set_device_name(ipc, config, name).await
    }

    pub async fn status(
        &mut self,
        ipc: Option<&Path>,
        config: Option<&Path>,
    ) -> Result<Option<Status>> {
        if let Some(child) = &mut self.child {
            if let Some(status) = child.child.try_wait()? {
                self.child = None;
                anyhow::bail!("private gateway exited with {status}");
            }
            return Ok(Some(
                paxri_control::request(&child.endpoint, paxri_control::Command::Status).await?,
            ));
        }
        super::discover(ipc, config).await
    }

    pub async fn open(
        &mut self,
        ipc: Option<&Path>,
        config: Option<PathBuf>,
    ) -> Result<Option<Status>> {
        if config.is_none()
            && (ipc.is_some() || paxri_ipc::ipc_from_env().is_some())
            && let Some(active) = super::discover(ipc, None).await?
        {
            return Ok(Some(active));
        }
        let profile = profile_path(config.clone())?;
        if file::startup(&profile)? == Startup::Temporary {
            return self.start_private(Some(profile)).await;
        }
        super::open(ipc, config).await
    }

    pub async fn manage(
        &mut self,
        action: Action,
        ipc: Option<&Path>,
        config: Option<PathBuf>,
    ) -> Result<Option<Status>> {
        let profile = profile_path(config)?;
        if self.child.is_some() {
            match action {
                Action::Stop => {
                    self.stop_private().await?;
                    return Ok(None);
                }
                Action::Restart => {
                    self.stop_private().await?;
                    return self.start_private(Some(profile)).await;
                }
                Action::Startup { mode: Some(mode) } if mode != Startup::Temporary => {
                    let path = profile.clone();
                    let address = ipc.map(Path::to_owned).or_else(paxri_ipc::ipc_from_env);
                    let launcher = super::lock_launcher(Some(&profile)).await?;
                    tokio::task::spawn_blocking(move || {
                        super::startup::configure(&path, address.as_deref(), mode)
                    })
                    .await??;
                    self.stop_private().await?;
                    drop(launcher);
                    return super::open(ipc, Some(profile)).await;
                }
                _ => return self.status(ipc, Some(&profile)).await,
            }
        }
        if matches!(action, Action::Start | Action::Restart)
            && file::startup(&profile)? == Startup::Temporary
        {
            return self.start_private(Some(profile)).await;
        }
        let active = super::apply(action, ipc, Some(profile.clone())).await?;
        if matches!(
            action,
            Action::Startup {
                mode: Some(Startup::Temporary)
            }
        ) {
            if let Some(address) = active.and_then(|s| s.ipc_path) {
                paxri_control::shutdown(&paxri_ipc::shared_endpoint(address)).await?;
            }
            return self.start_private(Some(profile)).await;
        }
        Ok(active)
    }
}
