//! Coordinate one portable installation with the gateway that belongs to it.
use crate::{
    Command, Dashboard, GuiChange, Workspace, gateway,
    components::{self, ButtonVariant::Destructive, Dialog, DialogContent, DialogMode},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{prelude::*, App, Context, div, px, size};
use paxri_control::{UpdateMode, UpdateShutdown};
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

    fn has_active_sessions(&self, cx: &App) -> bool {
        self.terminal_sessions.values().any(|sessions| sessions.has_active_terminal(cx))
    }

    fn confirm_install(&mut self, package: Arc<Download>, cx: &mut Context<Self>) {
        let dashboard = cx.entity();
        cx.defer(move |cx| {
            let owner = cx.active_window().into_iter().chain(cx.windows())
                .filter_map(|window| window.downcast::<Workspace>())
                .find(|window| Dialog::modal_child((*window).into(), cx).is_none());
            let Some(owner) = owner else {
                components::notify_active("Update ready. Select Restart to update when you're done.", cx);
                return;
            };
            let _ = owner.update(cx, |_, window, cx| {
                Dialog::open(
                    window, cx, DialogMode::Modal, "Stop sessions and update?",
                    size(px(460.), px(260.)), dashboard, None,
                    move |view, ui, cx| {
                        let item = package.clone();
                        let confirm = ui.button(Destructive, "confirm-install", "Stop and update")
                            .disabled(view.saving || view.gateway_action.is_some() || view.updates.installing())
                            .on_click(cx.listener(move |view, _, window, cx| {
                                window.remove_window();
                                Updates::accept_install(view, item.clone(), cx);
                            }));
                        let body = div().flex().flex_col().gap_2()
                            .child(format!("Installing Paxri {} will close terminal tabs and end all sessions hosted on this device, including detached sessions.", package.release.label()))
                            .child(ui.muted("Save your work first. Restarting the gateway disconnects other clients and interrupts transfers and port forwarding."));
                        DialogContent::new(body, "Cancel").action(confirm)
                    },
                );
            });
        });
    }

    fn install(&mut self, package: Arc<Download>, mode: UpdateMode, cx: &mut Context<Self>) {
        if self.saving || self.gateway_action.is_some() {
            Updates::install_finished(self, Some("Wait for pending changes to finish.".into()), cx);
            return;
        }
        let gateway = self.gateway.clone();
        let address = self.address.clone();
        let profile = self.config_path.clone();
        let runtime = self.runtime.clone();
        // Verify the installation and gateway before interrupting any terminal.
        let prepare = self.runtime.spawn_blocking(move || -> Result<_> {
            let prepared = desktop::Prepared::new(&package)?;
            let mut gateway = runtime.block_on(gateway.lock_owned());
            let current = runtime.block_on(gateway.status(address.as_deref(), profile.as_deref()))?;
            let mut endpoint = None;
            let mut resident = None;
            if let Some(status) = current {
                ensure!(
                    status.user_managed
                        && status.updates.is_some()
                        && status.executable.is_some()
                        && gateway::other_installation(&status).is_none(),
                    "Stop the externally managed or older gateway before updating."
                );
                endpoint = Some(status.local_endpoint.context("Missing gateway endpoint")?);
                let config = status.config_path.context("Missing gateway profile")?;
                resident = status.ipc_path.map(|ipc| Resident { ipc, config });
            }
            Ok((prepared, gateway, endpoint, resident))
        });
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let result: Result<UpdateShutdown> = async {
                let (prepared, mut gateway, endpoint, resident) = prepare.await??;
                // Leave views intact until the user agrees to interrupt them.
                if mode == UpdateMode::Confirmed {
                    this.update(cx, |view, cx| view.disconnect_terminal_views(cx))?;
                } else if this.update(cx, |view, cx| view.has_active_sessions(cx))? {
                    return Ok(UpdateShutdown::Busy);
                }
                // Keep shutdown, replacement and rollback together even if the last window closes.
                let handle = runtime.clone();
                runtime.spawn_blocking(move || -> Result<_> {
                    if let Some(endpoint) = endpoint {
                        let shutdown = handle.block_on(paxri_control::shutdown_for_update(&endpoint, mode))?;
                        if shutdown == UpdateShutdown::Busy {
                            return Ok(shutdown);
                        }
                        if resident.is_none() {
                            handle.block_on(gateway.stop_private())?;
                        }
                    }
                    activate(prepared, resident)?;
                    Ok(UpdateShutdown::Stopped)
                }).await?
            }.await;
            let _ = this.update(cx, |view, cx| match result {
                Ok(UpdateShutdown::Stopped) => cx.quit(),
                Ok(UpdateShutdown::Busy) => Updates::request_confirmation(view, cx),
                Err(error) => {
                    Updates::install_finished(view, Some(format!("{error:#}")), cx);
                    view.send(Command::Status, cx);
                }
            });
        }).detach();
    }
}

fn activate(prepared: desktop::Prepared, resident: Option<Resident>) -> Result<()> {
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
