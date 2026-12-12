use super::settings_catalog as catalog;
use crate::{
    Dashboard, GatewayOffline,
    components::{
        ButtonVariant::{Destructive, Secondary}, Dialog, DialogContent, DialogMode, DialogSuccess,
        Icon, Select, SettingsGroup, SettingsSection, SettingsTable,
        Ui, actions, setting_field,
    },
    theme::{self, Appearance, CONTROL_RADIUS, SPACE_2, SPACE_3},
};
use paxri_pages::settings::{about, controls::{setting_choice, theme_cards}, shortcuts};
use gpui::{prelude::*, *};
use paxri_config::gui::TabPlacement;
use paxri_client::gateway::Action;
use paxri_config::startup::{GatewayChange, SessionKeepAlive, Startup};
use paxri_control::{Command, GuiChange};

impl Dashboard {
    fn confirm_reset_app_settings(&self, window: &mut Window, cx: &mut Context<Self>) {
        let dashboard = cx.entity();
        Dialog::open(
            window, cx, DialogMode::Modal, about::RESET_TITLE, size(px(460.), px(284.)),
            dashboard, None,
            |view, ui, cx| {
                let reset = ui.button(Destructive, "confirm-reset-app", about::RESET_LABEL)
                    .disabled(view.saving)
                    .on_click(cx.listener(|v, _, w, cx| {
                        v.send_from_dialog(
                            Command::SetGui { change: GuiChange::Reset },
                            w, DialogSuccess::Close, cx,
                        );
                    }));
                DialogContent::new(about::reset_body(ui), "Cancel").action(reset)
            },
        );
    }

    fn appearance_settings(&self, ui: Ui, cx: &Context<Self>) -> SettingsGroup {
        let settings = theme::current(cx);
        let cards = theme_cards(ui, settings.appearance, cx.listener(|view, mode: &Appearance, _, cx| {
            view.send(Command::SetGui { change: GuiChange::Appearance(*mode) }, cx);
        }));
        let mut group = SettingsGroup::new(catalog::APPEARANCE);
        group.setting(catalog::THEME, cards);
        let position = Select::new(
            "tab-placement",
            settings.tab_placement,
            cx.listener(|view, placement: &TabPlacement, _, cx| {
                view.send(
                    Command::SetGui {
                        change: GuiChange::TabPlacement(*placement),
                    },
                    cx,
                );
            }),
        )
        .option_with_icon(TabPlacement::Top, "Top", Icon::TabsOnTop)
        .option_with_icon(TabPlacement::Left, "Left", Icon::TabsOnLeft);
        group.setting(catalog::TAB_PLACEMENT, setting_field(position));
        group
    }

    fn gateway_settings(&self, ui: Ui, cx: &Context<Self>) -> SettingsGroup {
        let online = self.status.is_some();
        let external = self.status.as_ref().is_some_and(|s| !s.user_managed);
        let (state, color) = match (self.gateway_transition(), &self.offline) {
            (Some(label), _) => (label, ui.colors.muted_foreground),
            _ if online => ("Running", ui.colors.success),
            (_, Some(GatewayOffline::Stopped)) => ("Stopped", ui.colors.muted_foreground),
            (_, Some(GatewayOffline::Failed(_))) => ("Offline", ui.colors.warning),
            _ => ("Connecting", ui.colors.muted_foreground),
        };
        let mut group = SettingsGroup::new(catalog::GATEWAY);
        let status_hint = if self
            .status
            .as_ref()
            .and_then(paxri_client::gateway::other_installation)
            .is_some()
        {
            "Running from a different installation."
        } else {
            ""
        };
        group.add(
            "",
            "Gateway status",
            status_hint,
            &format!("runtime process {state}"),
            actions().justify_end().child(ui.status_badge(state, color)),
        );

        let actions_hint = if external {
            "Startup and shutdown are controlled by the service manager."
        } else {
            "Start, stop or restart the local gateway."
        };
        let mut controls = actions().justify_end();
        if external {
            controls = controls.child(ui.muted("Service-managed").whitespace_nowrap());
        } else {
            for (id, text, action) in if online {
                vec![
                    ("gateway-restart", "Restart", Action::Restart),
                    ("gateway-stop", "Stop", Action::Stop),
                ]
            } else {
                vec![("gateway-start", "Start gateway", Action::Start)]
            } {
                controls = controls.child(
                    ui.button(Secondary, id, text)
                        .on_click(cx.listener(move |v, _, _, cx| v.manage(action, cx))),
                );
            }
        }
        group.add(
            "",
            "Gateway actions",
            actions_hint,
            "runtime process start stop restart",
            controls,
        );
        let policy = if external {
            setting_field(
                ui.muted(format!("{} · Service-managed", self.startup.label()))
                    .text_right(),
            )
        } else {
            setting_choice(
                "gateway-startup",
                self.startup,
                Startup::ALL,
                Startup::label,
                cx.listener(|view, choice: &Startup, _, cx| {
                    view.manage(Action::Startup { mode: Some(*choice) }, cx)
                }),
            )
        };
        group.setting(catalog::STARTUP, policy);
        #[cfg(unix)]
        if self.status.as_ref().is_none_or(|s| s.configured_ipc_transport.is_some()) {
            use paxri_config::startup::IpcTransport;
            group.setting(catalog::IPC_TRANSPORT, setting_choice(
                "gateway-ipc-transport", self.ipc_transport, IpcTransport::ALL, IpcTransport::label,
                cx.listener(|view, choice: &IpcTransport, _, cx| {
                    view.send(Command::SetGateway { change: GatewayChange::IpcTransport(*choice) }, cx)
                }),
            ));
        }
        group.setting(
            catalog::SESSION_KEEP_ALIVE,
            setting_choice(
                "gateway-session-keep-alive",
                self.session_keep_alive,
                SessionKeepAlive::ALL,
                SessionKeepAlive::label,
                cx.listener(|view, choice: &SessionKeepAlive, _, cx| {
                    view.send(
                        Command::SetGateway {
                            change: GatewayChange::SessionKeepAlive(*choice),
                        },
                        cx,
                    )
                }),
            ),
        );

        let toggle = ui
            .button(
                crate::components::ButtonVariant::Ghost,
                "gateway-details",
                if self.gateway_details {
                    "Hide details"
                } else {
                    "Show details"
                },
            )
            .icon(if self.gateway_details {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            })
            .on_click(cx.listener(|v, _, _, cx| {
                v.gateway_details = !v.gateway_details;
                cx.notify();
            }));
        let diagnostics = group.add(
            "",
            "Gateway details",
            "Inspect the executable, startup registration, local IPC and configuration path.",
            "runtime diagnostics task scheduler socket",
            toggle,
        );
        if self.gateway_details {
            let mut lines = Vec::new();
            if let Some(image) = self
                .status
                .as_ref()
                .and_then(paxri_client::gateway::running_image)
            {
                lines.push(image);
            }
            #[cfg(windows)]
            lines.extend(self.startup_report.iter().cloned());
            #[cfg(unix)]
            if let Some(kind) = self.status.as_ref().and_then(|s| s.ipc_transport) {
                lines.push(format!("Active IPC transport · {}", kind.label()));
            }
            lines.push(format!(
                "Local IPC · {}",
                self.active_address()
                    .unwrap_or_else(paxri_ipc::default_endpoint)
            ));
            if let Some(path) = &self.config_path {
                lines.push(format!("Configuration · {}", path.display()));
            }
            diagnostics.details = Some(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .p(SPACE_3)
                    .rounded(CONTROL_RADIUS)
                    .bg(rgb(ui.colors.card))
                    .children(lines.into_iter().map(|line| ui.muted(line)))
                    .into_any_element(),
            );
        }
        if let Some(s) = &self.status {
            let id = s.device_id.clone();
            group.add(
                "",
                "Device ID",
                "Copy the full identifier for this device.",
                "runtime identity",
                actions()
                    .justify_end()
                    .child(
                        ui.muted(
                            paxri_config::peer_id::default_prefix(&s.device_id).to_owned(),
                        )
                        .flex_none()
                        .whitespace_nowrap(),
                    )
                    .child(ui.button(Secondary, "copy-id", "Copy ID").on_click(move |_, w, cx| {
                        crate::components::copy_with_feedback(id.clone(), "Device ID copied", w, cx);
                    })),
            );
        }
        group
    }

    pub(super) fn settings_groups(
        &self,
        ui: Ui,
        cx: &Context<Self>,
        requested: Option<SettingsTable>,
    ) -> (Option<SettingsTable>, Vec<SettingsGroup>) {
        type Builder<'a> = Box<dyn FnOnce() -> SettingsGroup + 'a>;
        let mut sources: Vec<(SettingsSection, Builder<'_>)> = Vec::new();
        sources.push((catalog::DEVICE, Box::new(move || self.device_settings(ui))));
        sources.push((
            catalog::GATEWAY,
            Box::new(move || self.gateway_settings(ui, cx)),
        ));
        sources.push((catalog::PERMISSIONS, Box::new(move || {
            let global = match &self.status {
                Some(status) => status.permissions.as_ref().map(|policy| policy.global),
                None => Some(self.offline_permissions),
            };
            let view = cx.entity().downgrade();
            paxri_pages::settings::permissions::global_group(ui, global, move |change, _, cx| {
                let _ = view.update(cx, |view, cx| view.send(Command::SetPermission { change }, cx));
            })
        })));
        sources.push((
            catalog::NETWORK,
            Box::new(move || self.network_settings(ui, cx)),
        ));
        sources.push((
            catalog::APPEARANCE,
            Box::new(move || self.appearance_settings(ui, cx)),
        ));
        sources.push((
            catalog::TERMINAL,
            Box::new(move || self.terminal_settings(ui, cx)),
        ));
        let view = cx.entity().downgrade();
        let change = move |change, _: &mut Window, cx: &mut App| {
            let _ = view.update(cx, |view, cx| view.change_terminal_setting(change, cx));
        };
        let feature_change = change.clone();
        sources.push((
            catalog::TERMINAL_CONTROLS,
            Box::new(move || shortcuts::features_group(ui, cx, feature_change)),
        ));
        sources.push((
            catalog::SHORTCUTS,
            Box::new(move || shortcuts::group(ui, cx, change)),
        ));
        sources.push((
            catalog::ABOUT,
            Box::new(move || SettingsGroup::about(ui, &self.updates, cx, |url, cx| cx.open_url(url))),
        ));
        sources.push((
            catalog::ABOUT,
            Box::new(move || self.updates.preferences(ui,
                self.status.as_ref().is_none_or(|status| status.updates.is_some()), cx)),
        ));
        sources.push((
            catalog::ABOUT,
            Box::new(move || SettingsGroup::reset_app(
                ui,
                self.status.as_ref().is_none_or(|status| status.gui_reset),
                cx.listener(|view, _, w, cx| view.confirm_reset_app_settings(w, cx)),
            )),
        ));
        let selected = requested.map(|page| {
            if sources.iter().any(|(s, _)| catalog::page_for(*s).table == page) {
                page
            } else {
                catalog::GATEWAY.table
            }
        });
        let groups = sources
            .into_iter()
            .map(|(section, build)| {
                if selected.is_none_or(|page| catalog::page_for(section).table == page) {
                    build()
                } else {
                    SettingsGroup::new(section)
                }
            })
            .collect();
        (selected, groups)
    }

    pub(super) fn open_config_file(&self, path: std::path::PathBuf, window: AnyWindowHandle, cx: &mut Context<Self>) {
        let prepare = self.runtime.spawn_blocking(move || -> anyhow::Result<std::path::PathBuf> {
            let path = std::path::absolute(path)?;
            if !path.try_exists()? {
                paxri_config::file::init(&path)?;
            }
            Ok(path)
        });
        cx.spawn(async move |_, cx| {
            match prepare.await.map_err(anyhow::Error::from).and_then(|r| r) {
                Ok(path) => {
                    let _ = cx.update(|cx| cx.open_with_system(&path));
                }
                Err(error) => {
                    let _ = cx.update(|cx| crate::components::Toast::show(format!("Open config file: {error:#}"), window, cx));
                }
            }
        })
        .detach();
    }

    pub(crate) fn commit_device_name(&mut self, cx: &mut Context<Self>) {
        if let Some(name) = self.name_field.changed_value(cx) {
            self.send(
                Command::SetDeviceName {
                    name: (!name.is_empty()).then_some(name),
                },
                cx,
            );
        }
    }

    fn device_settings(&self, ui: Ui) -> SettingsGroup {
        let field = if self.status.is_some() || self.config_path.is_some() {
            self.name_field.render()
        } else {
            ui.muted("Connect to the gateway or select its node TOML with --config.")
                .text_right()
        };
        SettingsGroup::device(field)
    }
}
