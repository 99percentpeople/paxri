//! Coordinate one portable installation with the gateway that belongs to it.
use crate::{Command, Dashboard, GuiChange, Workspace, components, gateway};
use anyhow::{Context as _, Result, ensure};
use gpui::Context;
use paxri_pages::settings::updates::{Download, UpdateHost, Updates, updater::desktop};
use std::{
    env,
    path::{Path, PathBuf},
    sync::Arc,
};

impl UpdateHost for Dashboard {
    fn updates(&mut self) -> &mut Updates {
        &mut self.updates
    }

    fn announce(&self, message: String, cx: &mut Context<Self>) {
        components::notify_active(message, cx);
    }

    fn preference(&mut self, change: GuiChange, cx: &mut Context<Self>) {
        self.send(Command::SetGui { change }, cx);
    }

    fn install(&mut self, package: Arc<Download>, cx: &mut Context<Self>) {
        if Workspace::has_active_terminal(cx) {
            self.updates.defer("Close active terminal tabs before updating.");
        } else if self.saving || self.gateway_action.is_some() {
            self.updates.defer("Wait for pending changes to finish.");
        } else {
            self.updates.installing_now();
            let gateway = self.gateway.clone();
            let address = self.address.clone();
            let profile = self.config_path.clone();
            let runtime = self.runtime.clone();
            // Keep shutdown, replacement and rollback together even if the last window closes.
            let worker = self.runtime.spawn_blocking(move || -> Result<()> {
                let prepared = desktop::Prepared::new(&package)?;
                let mut gateway = gateway.blocking_lock();
                let current = runtime.block_on(gateway.status(address.as_deref(), profile.as_deref()))?;
                let mut resident = None;
                if let Some(status) = current {
                    ensure!(
                        status.user_managed
                            && status.updates.is_some()
                            && status.executable.is_some()
                            && gateway::other_installation(&status).is_none(),
                        "Stop the externally managed or older gateway before updating."
                    );
                    let endpoint = status
                        .local_endpoint
                        .as_ref()
                        .context("Missing gateway endpoint")?;
                    let config = status.config_path.context("Missing gateway profile")?;
                    runtime.block_on(paxri_control::shutdown_for_update(endpoint))?;
                    if let Some(ipc) = status.ipc_path {
                        resident = Some(Resident { ipc, config });
                    } else {
                        runtime.block_on(gateway.stop_private())?;
                    }
                }
                let original = env::current_exe()?;
                let result = prepared.activate(|bin| {
                    let exe = bin.join(format!("paxri-gui{}", env::consts::EXE_SUFFIX));
                    let mut next = desktop::command(&exe);
                    next.args(env::args_os().skip(1).filter(|arg| arg != "--after-update"))
                        .arg("--after-update");
                    let mut child = next.spawn().context("Launch updated desktop")?;
                    if let Some(service) = &resident
                        && let Err(error) = service.start(bin)
                    {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(error);
                    }
                    Ok(())
                });
                if result.is_err()
                    && let Some(service) = resident
                {
                    service
                        .start(original.parent().unwrap())
                        .context("Restart previous gateway")?;
                }
                result
            });
            cx.spawn(async move |this, cx| {
                let result = worker.await.map_err(anyhow::Error::from).and_then(|r| r);
                let _ = this.update(cx, |view, cx| match result {
                    Ok(()) => cx.quit(),
                    Err(error) => {
                        view.updates.install_finished(Some(format!("{error:#}")));
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }
}

struct Resident {
    ipc: PathBuf,
    config: PathBuf,
}

impl Resident {
    fn start(&self, bin: &Path) -> Result<()> {
        // The installed CLI resolves the new gateway beside itself, including after a bundle swap.
        let exe = bin.join(format!("paxri{}", env::consts::EXE_SUFFIX));
        let result = desktop::command(&exe)
            .arg("--ipc")
            .arg(&self.ipc)
            .arg("gateway")
            .arg("--config")
            .arg(&self.config)
            .arg("start")
            .output()?;
        ensure!(
            result.status.success(),
            "Gateway startup failed. {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(())
    }
}
