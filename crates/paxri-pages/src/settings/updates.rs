//! Shared update lifecycle for a single desktop dashboard or Android activity.
use super::{
    SettingsGroup, catalog,
    controls::{setting_choice, setting_toggle},
};
use gpui::{prelude::*, *};
use paxri_config::gui::{GuiChange, UpdateChannel, UpdateSettings};
use paxri_ui::{
    components::{
        ButtonVariant::{Ghost, Secondary},
        Icon, Ui, tooltip,
    },
    theme,
};
pub use paxri_control::UpdateMode;
pub use paxri_update::{self as updater, Download};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub trait UpdateHost: Sized + 'static {
    fn updates(&mut self) -> &mut Updates;
    fn has_active_sessions(&self, cx: &App) -> bool;
    fn confirm_install(&mut self, package: Arc<Download>, cx: &mut Context<Self>);
    fn install(&mut self, package: Arc<Download>, mode: UpdateMode, cx: &mut Context<Self>);
    fn announce(&self, message: String, cx: &mut Context<Self>);
    fn preference(&mut self, change: GuiChange, cx: &mut Context<Self>);
}

pub const INSTALL_TITLE: &str = "Close terminal tabs and update?";
pub const INSTALL_LABEL: &str = "Close tabs and update";

pub fn install_body(ui: Ui, package: &Download) -> Div {
    div().flex().flex_col().gap_2()
        .child(format!("Installing Paxri {} will close all terminal tabs on this device.", package.release.label()))
        .child(ui.muted("Save your work first. You can reopen sessions that are still running on the remote device."))
}

enum Check {
    Automatic,
    Manual,
    Download(updater::Release),
}

enum Phase {
    Idle,
    Checking(Check),
    Current,
    Available(updater::Release),
    Downloading {
        release: updater::Release,
        percent: u8,
    },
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
                            state.check(Check::Automatic, cx);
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

    pub fn install_finished<T: UpdateHost>(
        host: &mut T,
        error: Option<String>,
        cx: &mut Context<T>,
    ) {
        if let Some(message) = &error {
            host.announce(message.clone(), cx);
        }
        let state = host.updates();
        state.error = error;
        if let Phase::Installing(item) = &state.phase {
            state.phase = if state.settings.channel != item.release.channel {
                Phase::Idle
            } else if item.path().is_file() {
                Phase::Ready(item.clone())
            } else {
                Phase::Available(item.release.clone())
            };
        }
        cx.notify();
    }

    pub fn hint(&self, hint: &str) -> String {
        if let Some(error) = &self.error {
            return error.clone();
        }
        match &self.phase {
            Phase::Idle => hint.to_owned(),
            Phase::Checking(_) => "Looking for updates…".into(),
            Phase::Current => "You're up to date.".into(),
            Phase::Available(release) => format!("{} is available.", release.label()),
            Phase::Downloading { percent: 100, .. } => "Verifying update…".into(),
            Phase::Downloading { release, percent } => {
                format!("Downloading {} · {percent}%", release.label())
            }
            Phase::Ready(item) => format!("{} is ready to install.", item.release.label()),
            Phase::Installing(_) => "Installing update…".into(),
        }
    }

    pub(super) fn about_action<T: UpdateHost>(&self, ui: Ui, cx: &Context<T>) -> AnyElement {
        self.control(ui, false, cx)
    }

    /// Show the sidebar or drawer shortcut only for an available or pending update.
    pub fn sidebar_action<T: UpdateHost>(&self, ui: Ui, cx: &Context<T>) -> Option<AnyElement> {
        match self.phase {
            Phase::Idle | Phase::Current | Phase::Checking(Check::Automatic | Check::Manual) => None,
            _ => Some(self.control(ui, true, cx)),
        }
    }

    fn control<T: UpdateHost>(&self, ui: Ui, sidebar: bool, cx: &Context<T>) -> AnyElement {
        let id = if sidebar {
            "app-update"
        } else {
            "about-latest"
        };
        let mobile = cfg!(target_os = "android");
        let glyph = if mobile { 20. } else { 16. };
        let color = rgb(ui.colors.primary.background);
        let size = if mobile {
            px(40.)
        } else {
            theme::BUTTON_HEIGHT
        };
        let status = || {
            let hint = self.hint("");
            div()
                .id(id)
                .size(size)
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .text_color(color)
                .aria_label(hint.clone())
                .tooltip(tooltip(hint.into()))
        };
        let (icon, caption, label) = match &self.phase {
            Phase::Idle | Phase::Current => (Icon::Refresh, None, "Check for updates".to_owned()),
            Phase::Checking(_) | Phase::Installing(_) => {
                return status()
                    .child(Icon::Refresh.draw(glyph))
                    .with_animation(
                        if sidebar {
                            "sidebar-installing"
                        } else {
                            "about-busy"
                        },
                        Animation::new(Duration::from_millis(1200)).repeat(),
                        |icon, t| icon.opacity(0.5 + 0.5 * (2. * t - 1.).abs()),
                    )
                    .into_any_element();
            }
            Phase::Available(release) => (
                Icon::Download,
                Some("Download"),
                format!("Download · {}", release.label()),
            ),
            Phase::Downloading { percent, .. } => {
                let ring = ui.progress_ring(Icon::Download, *percent, glyph + 4.);
                return status()
                    .role(Role::ProgressIndicator)
                    .child(ring)
                    .into_any_element();
            }
            Phase::Ready(item) => {
                let action = if mobile { "Install" } else { "Restart to update" };
                (
                    Icon::Refresh,
                    Some(action),
                    format!("{action} · {}", item.release.label()),
                )
            }
        };
        let button = if !sidebar && let Some(caption) = caption {
            ui.button(Secondary, id, caption)
        } else {
            let glyph = div().flex().text_color(color).child(icon.draw(glyph));
            let button = ui.button(if sidebar { Ghost } else { Secondary }, id, glyph)
                .tooltip(tooltip(label.clone().into()));
            if mobile { button.touch_icon() } else { button.icon_only() }
        };
        button
            .role(Role::Button)
            .aria_label(label)
            .on_click(cx.listener(|host, _, _, cx| Self::act(host, cx)))
            .into_any_element()
    }

    fn act<T: UpdateHost>(host: &mut T, cx: &mut Context<T>) {
        let state = host.updates();
        match &state.phase {
            Phase::Idle | Phase::Current => state.check(Check::Manual, cx),
            // Dev reuses one URL. Its archive may have changed since the last daily check.
            Phase::Available(release) if release.channel == UpdateChannel::Dev => {
                state.check(Check::Download(release.clone()), cx)
            }
            Phase::Available(release) => state.download(release.clone(), true, cx),
            Phase::Ready(item) => {
                let item = item.clone();
                state.error = None;
                if host.has_active_sessions(cx) {
                    cx.notify();
                    host.confirm_install(item, cx);
                } else {
                    Self::begin_install(host, item, UpdateMode::IfIdle, cx);
                }
            }
            _ => {}
        }
    }

    /// Only the confirmation button authorizes interrupting gateway activity.
    pub fn accept_install<T: UpdateHost>(host: &mut T, item: Arc<Download>, cx: &mut Context<T>) {
        Self::begin_install(host, item, UpdateMode::Confirmed, cx);
    }

    pub fn request_confirmation<T: UpdateHost>(host: &mut T, cx: &mut Context<T>) {
        Self::install_finished(host, None, cx);
        if let Phase::Ready(item) = &host.updates().phase {
            let item = item.clone();
            host.confirm_install(item, cx);
        }
    }

    /// A prompt can outlive a channel change or be open in another window.
    /// Only the exact download the user saw may transition to Installing.
    fn begin_install<T: UpdateHost>(
        host: &mut T, item: Arc<Download>, mode: UpdateMode, cx: &mut Context<T>,
    ) {
        let state = host.updates();
        if !matches!(&state.phase, Phase::Ready(ready) if Arc::ptr_eq(ready, &item)) {
            return;
        }
        state.phase = Phase::Installing(item.clone());
        cx.notify();
        host.install(item, mode, cx);
    }

    fn check<T: UpdateHost>(&mut self, check: Check, cx: &mut Context<T>) {
        self.error = None;
        self.phase = Phase::Checking(check);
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
                let Phase::Checking(check) = &state.phase else { return };
                let automatic = matches!(check, Check::Automatic);
                // On Android the drawer and About page show background results without a toast.
                let announce = !automatic || !cfg!(target_os = "android");
                match result {
                    Ok(Ok(None)) => state.phase = Phase::Current,
                    Ok(Ok(Some(release))) if matches!(check, Check::Download(_)) || state.settings.auto_download => {
                        state.download(release, announce, cx)
                    }
                    Ok(Ok(Some(release))) => {
                        let label = release.label();
                        state.phase = Phase::Available(release);
                        if automatic && announce {
                            host.announce(format!("Paxri {label} is available."), cx);
                        }
                    }
                    _ if automatic => state.phase = Phase::Idle,
                    other => {
                        let message = match other {
                            Ok(Err(e)) => e.to_string(),
                            _ => "Could not check for updates.".into(),
                        };
                        state.error = Some(message.clone());
                        if let Check::Download(release) = check {
                            state.phase = Phase::Available(release.clone());
                            host.announce(message, cx);
                        } else {
                            state.phase = Phase::Idle;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn download<T: UpdateHost>(
        &mut self,
        release: updater::Release,
        announce: bool,
        cx: &mut Context<T>,
    ) {
        self.phase = Phase::Downloading {
            release: release.clone(),
            percent: 0,
        };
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
                        if generation == state.generation
                            && let Phase::Downloading {
                                percent: current, ..
                            } = &mut state.phase
                        {
                            *current = percent;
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
                        let label = item.release.label();
                        state.phase = Phase::Ready(Arc::new(item));
                        if announce {
                            host.announce(format!("Paxri {label} is ready to install."), cx);
                        }
                    }
                    other => {
                        if let Phase::Downloading { release, .. } = &state.phase {
                            state.phase = Phase::Available(release.clone());
                        }
                        let message = match other {
                            Ok(Err(e)) => e.to_string(),
                            _ => "Could not download update.".into(),
                        };
                        state.error = Some(message.clone());
                        if announce {
                            host.announce(message, cx);
                        }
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
