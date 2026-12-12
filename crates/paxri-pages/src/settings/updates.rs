//! Shared update lifecycle for a single desktop dashboard or Android activity.
use super::{
    SettingsGroup, catalog,
    controls::{setting_choice, setting_toggle},
};
use gpui::prelude::*;
use paxri_config::gui::{GuiChange, UpdateChannel, UpdateSettings};
use paxri_ui::{components::Ui, theme};
pub use paxri_update::{self as updater, Download};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub trait UpdateHost: Sized + 'static {
    fn updates(&mut self) -> &mut Updates;
    fn install(&mut self, package: Arc<Download>, cx: &mut Context<Self>);
    fn announce(&self, message: String, cx: &mut Context<Self>);
    fn preference(&mut self, change: GuiChange, cx: &mut Context<Self>);
}

enum Phase {
    Idle,
    Checking,
    Current,
    Available(updater::Release),
    Downloading(u8),
    Ready(Arc<Download>),
    Installing(Arc<Download>),
}

pub struct Updates {
    phase: Phase,
    error: Option<String>,
    settings: UpdateSettings,
    runtime: tokio::runtime::Handle,
    directory: Option<PathBuf>,
    job: Option<tokio::task::AbortHandle>,
    generation: u64,
}

impl Drop for Updates {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
}

impl Updates {
    pub fn new<T: UpdateHost>(
        runtime: tokio::runtime::Handle,
        directory: Option<PathBuf>,
        cx: &mut Context<T>,
    ) -> Self {
        cx.observe_global::<theme::Preferences>(|view, cx| {
            let settings = theme::current(cx).updates;
            let state = view.updates();
            if state.settings.channel != settings.channel && !state.installing() {
                if let Some(job) = state.job.take() {
                    job.abort();
                }
                state.generation += 1;
                state.phase = Phase::Idle;
                state.error = None;
            }
            state.settings = settings;
            cx.notify();
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let mut delay = Duration::from_secs(10);
            loop {
                cx.background_executor().timer(delay).await;
                if this
                    .update(cx, |view, cx| {
                        let state = view.updates();
                        if state.settings.auto_check
                            && matches!(
                                state.phase,
                                Phase::Idle | Phase::Current | Phase::Available(_)
                            )
                        {
                            state.check(true, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
                delay = Duration::from_secs(24 * 3600);
            }
        })
        .detach();
        Self {
            phase: Phase::Idle,
            settings: theme::current(cx).updates,
            error: None,
            runtime,
            directory,
            job: None,
            generation: 0,
        }
    }

    pub fn installing(&self) -> bool {
        matches!(self.phase, Phase::Installing(_))
    }

    pub fn install_finished(&mut self, error: Option<String>) {
        self.error = error;
        if let Phase::Installing(item) = &self.phase {
            if self.settings.channel == item.release.channel && item.path().is_file() {
                self.phase = Phase::Ready(item.clone());
            } else {
                self.phase = Phase::Idle;
            }
        }
    }

    pub fn hint(&self, hint: &str) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        match &self.phase {
            Phase::Idle => hint.to_owned(),
            Phase::Checking => "Looking for updates…".into(),
            Phase::Current => "You're up to date.".into(),
            Phase::Available(release) => format!("{} is available.", release.label()),
            Phase::Downloading(_) => "Downloading and verifying the update…".into(),
            Phase::Ready(item) => format!("{} is ready to install.", item.release.label()),
            Phase::Installing(_) => "Installing update…".into(),
        }
    }

    pub fn button(&self) -> (String, bool) {
        match &self.phase {
            Phase::Idle | Phase::Current => ("Check for updates".into(), true),
            Phase::Checking => ("Checking…".into(), false),
            Phase::Available(release) => (format!("Update to {}", release.label()), true),
            Phase::Downloading(n) => (format!("Downloading {n}%"), false),
            Phase::Ready(_) if cfg!(target_os = "android") => ("Install update".into(), true),
            Phase::Ready(_) => ("Restart to update".into(), true),
            Phase::Installing(_) => ("Installing…".into(), false),
        }
    }

    pub fn act<T: UpdateHost>(host: &mut T, cx: &mut Context<T>) {
        let state = host.updates();
        match &state.phase {
            Phase::Idle | Phase::Current => state.check(false, cx),
            Phase::Available(release) => state.download(release.clone(), cx),
            Phase::Ready(item) => {
                let item = item.clone();
                state.error = None;
                host.install(item, cx);
            }
            _ => {}
        }
    }

    pub fn defer(&mut self, message: &str) {
        self.error = Some(message.to_owned());
    }

    pub fn installing_now(&mut self) {
        if let Phase::Ready(item) = &self.phase {
            self.phase = Phase::Installing(item.clone());
        }
    }

    fn check<T: UpdateHost>(&mut self, automatic: bool, cx: &mut Context<T>) {
        self.error = None;
        self.phase = Phase::Checking;
        cx.notify();
        let generation = self.generation;
        let task = self.runtime.spawn(updater::check(self.settings.channel));
        self.job = Some(task.abort_handle());
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |host, cx| {
                let state = host.updates();
                if generation != state.generation {
                    return;
                }
                state.job = None;
                match result {
                    Ok(Ok(None)) => state.phase = Phase::Current,
                    Ok(Ok(Some(release))) if state.settings.auto_download => {
                        state.download(release, cx)
                    }
                    Ok(Ok(Some(release))) => {
                        let label = release.label();
                        state.phase = Phase::Available(release);
                        if automatic {
                            host.announce(
                                format!("paxri {label} is available in Settings → About paxri."),
                                cx,
                            );
                        }
                    }
                    other => {
                        state.phase = Phase::Idle;
                        if !automatic {
                            state.error = Some(match other {
                                Ok(Err(e)) => e.to_string(),
                                _ => "Could not check for updates.".into(),
                            });
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn download<T: UpdateHost>(&mut self, release: updater::Release, cx: &mut Context<T>) {
        self.phase = Phase::Downloading(0);
        self.error = None;
        cx.notify();
        let (tx, rx) = async_channel::unbounded();
        let generation = self.generation;
        let directory = self.directory.clone();
        let task = self.runtime.spawn(async move {
            updater::download(release, directory.as_deref(), |percent| {
                let _ = tx.try_send(percent);
            })
            .await
        });
        self.job = Some(task.abort_handle());
        cx.spawn(async move |this, cx| {
            while let Ok(percent) = rx.recv().await {
                if this
                    .update(cx, |host, cx| {
                        let state = host.updates();
                        if generation == state.generation {
                            state.phase = Phase::Downloading(percent);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = task.await;
            let _ = this.update(cx, |host, cx| {
                let state = host.updates();
                if generation != state.generation {
                    return;
                }
                state.job = None;
                match result {
                    Ok(Ok(item)) => {
                        state.phase = Phase::Ready(Arc::new(item));
                        host.announce(
                            "Update ready. Open Settings → About paxri to install.".into(),
                            cx,
                        );
                    }
                    other => {
                        state.phase = Phase::Idle;
                        state.error = Some(match other {
                            Ok(Err(e)) => e.to_string(),
                            _ => "Could not download update.".into(),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn preferences<T: UpdateHost>(
        &self,
        ui: Ui,
        editable: bool,
        cx: &Context<T>,
    ) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::ABOUT);
        group.id = "app-updates";
        let editable = editable && !self.installing();
        let settings = self.settings;
        let label = |channel| match channel {
            UpdateChannel::Stable => "Stable",
            UpdateChannel::Dev => "Dev",
        };
        let control = if editable {
            setting_choice(
                "update-channel",
                settings.channel,
                [UpdateChannel::Stable, UpdateChannel::Dev],
                label,
                cx.listener(|host, value: &UpdateChannel, _, cx| {
                    host.preference(GuiChange::UpdateChannel(*value), cx)
                }),
            )
        } else {
            ui.muted(label(settings.channel))
        };
        group.setting(catalog::UPDATE_CHANNEL, control);
        for (spec, value, change) in [
            (
                catalog::AUTO_CHECK,
                settings.auto_check,
                GuiChange::AutoCheck as fn(bool) -> GuiChange,
            ),
            (
                catalog::AUTO_DOWNLOAD,
                settings.auto_download,
                GuiChange::AutoDownload,
            ),
        ] {
            group.setting(
                spec,
                setting_toggle(
                    ui,
                    spec.key,
                    value,
                    editable,
                    cx.listener(move |host, on: &bool, _, cx| host.preference(change(*on), cx)),
                ),
            );
        }
        group
    }
}
