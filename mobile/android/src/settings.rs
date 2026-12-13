use super::*;
use paxri_config::{NativeChange, file, gui::GuiChange, startup::GatewayChange};
use paxri_pages::settings::{
    SettingsGroup, SettingsLayout, SettingsPage, SettingsSection, catalog,
    controls::{mobile_category_row, setting_field, setting_toggle, theme_cards},
    network_restart_hint, shortcuts,
};
use paxri_ui::{
    components::{ButtonVariant, Icon, actions},
    theme::{self, Appearance, CONTROL_RADIUS, SPACE_2, SPACE_3},
};
use std::path::{Path, PathBuf};

pub(super) fn config_path(dir: Option<&Path>) -> anyhow::Result<PathBuf> {
    dir.map(|dir| dir.join(profile::CONFIG_FILE))
        .ok_or_else(|| anyhow::anyhow!("App storage unavailable"))
}

impl Mobile {
    pub(super) fn settings_column() -> Div {
        div()
            .flex_1()
            .min_w_0()
            .max_w(paxri_pages::settings::MAX_WIDTH)
            .flex()
            .flex_col()
            .gap_2()
    }

    pub(super) fn settings_body(
        &self,
        id: impl Into<ElementId>,
        content: impl IntoElement,
        with_handle: bool,
    ) -> paxri_ui::components::ScrollArea {
        let area = paxri_ui::components::ScrollArea::new(
            id,
            div()
                .p_4()
                .child(div().w_full().flex().justify_center().child(content)),
        );
        if with_handle {
            area.with_handle(self.settings_scroll.clone())
        } else {
            area
        }
    }

    pub(super) fn commit_device_name(&mut self, cx: &mut App) {
        let input = self.name_input.read(cx);
        if input.is_composing() {
            return;
        }
        let value = input.text().trim().to_owned();
        if value != DEVICE_NAME.borrow().custom {
            if let Err(error) =
                config_path(self.data_dir.as_deref()).and_then(|path| file::set_device_name(&path, (!value.is_empty()).then_some(&value)))
            {
                Toast::show(format!("{error:#}"), self.window, cx);
                return;
            }
            DEVICE_NAME.send_modify(|names| names.custom = value.clone());
            Toast::show("Device name saved", self.window, cx);
        }
        self.name_input
            .update(cx, |input, cx| input.set_text(&value, cx));
    }

    pub(super) fn sync_relay_editor(&self, cx: &mut App) {
        let nodes = self.client.as_ref().filter(|_| self.gateway_status.is_running()).map(|_| self.presence.relays.as_slice());
        self.node_editors.sync(self.saved_native.directory_urls.as_deref(), self.saved_native.configured_relays(),
            self.saved_native.turn.urls.as_deref(), nodes, nodes.and(self.presence.directory.as_ref()), cx);
    }

    pub(super) fn save_native(&mut self, change: NativeChange, cx: &mut Context<Self>) -> Result<(), String> {
        let path = config_path(self.data_dir.as_deref()).map_err(|e| e.to_string())?;
        let native = match file::set_native(&path, change, true) {
            Ok(native) => native,
            Err(error) => {
                if let Ok(local) = file::read_local(&path) {
                    self.saved_native = local.native;
                    self.sync_relay_editor(cx);
                }
                return Err(format!("{error:#}"));
            }
        };
        if let Some(client) = &self.client { client.set_directories(native.directory_urls.as_deref()); }
        if native != self.saved_native {
            Toast::show("Network settings saved", self.window, cx);
        }
        self.saved_native = native;
        self.sync_relay_editor(cx);
        cx.notify();
        Ok(())
    }

    fn change_native(&mut self, change: NativeChange, cx: &mut Context<Self>) {
        if let Err(error) = self.save_native(change, cx) { Toast::show(error, self.window, cx); }
    }

    pub(super) fn change_permission(&mut self, change: paxri_config::permissions::Change, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            match config_path(self.data_dir.as_deref()).and_then(|path| file::set_permission(&path, &change)) {
                Ok(config) => self.permissions = config.policy(),
                Err(error) => Toast::show(format!("{error:#}"), self.window, cx),
            }
            cx.notify();
            return;
        };
        let worker = self.rt.spawn(async move { client.set_permission(change).await });
        cx.spawn(async move |this, cx| {
            let result = worker.await.map_err(anyhow::Error::from).and_then(|r| r);
            let _ = this.update(cx, move |view, cx| {
                match result {
                    Ok(policy) => view.permissions = policy,
                    Err(error) => Toast::show(format!("{error:#}"), view.window, cx),
                }
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn change_gateway(
        &mut self,
        change: GatewayChange,
        cx: &mut Context<Self>,
    ) -> bool {
        match config_path(self.data_dir.as_deref())
            .and_then(|path| file::set_gateway(&path, change, true))
        {
            Ok(settings) => {
                self.gateway_policy = GatewayPolicy::from(&settings);
                GATEWAY.set_policy(self.gateway_policy);
                cx.notify();
                true
            }
            Err(error) => {
                Toast::show(format!("Saving gateway settings: {error:#}"), self.window, cx);
                false
            }
        }
    }

    pub(super) fn change_gui(&mut self, change: GuiChange, cx: &mut Context<Self>) -> bool {
        let reset = matches!(change, GuiChange::Reset);
        let sync_theme = reset || matches!(change, GuiChange::Appearance(_));
        match config_path(self.data_dir.as_deref())
            .and_then(|path| file::set_gui(&path, change, true))
        {
            Ok(settings) => {
                if sync_theme {
                    sync_app_theme(&self.android, settings.appearance);
                }
                if reset {
                    self.terminal_zoom = settings.terminal.zoom.unwrap_or(1.);
                    self.key_editor = None;
                }
                self.font = cx
                    .global::<theme::fonts::MonospaceFonts>()
                    .resolve(&settings.terminal);
                self.update_session_fonts();
                self.keybar = settings.keybar.clone().unwrap_or_default();
                *HARDWARE_CONTROLS.lock().unwrap() = settings.controls.clone();
                theme::apply(settings, cx);
                if reset {
                    self.terminal_settings.reset_inputs(cx);
                }
                cx.notify();
                true
            }
            Err(error) => {
                Toast::show(format!("Saving settings: {error:#}"), self.window, cx);
                false
            }
        }
    }

    fn gateway_settings(&self, ui: Ui, cx: &Context<Self>) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::GATEWAY);
        let state = self.gateway_status.label();
        let color = match &self.gateway_status {
            GatewayStatus::Running { .. } => ui.colors.success,
            GatewayStatus::Failed(_) => ui.colors.warning,
            GatewayStatus::Stopped
            | GatewayStatus::Starting
            | GatewayStatus::Stopping
            | GatewayStatus::Restarting => ui.colors.muted_foreground,
        };
        let status_hint = match &self.gateway_status {
            GatewayStatus::Running {
                connected_count,
                paired_count,
                ..
            } => {
                if *paired_count == 0 {
                    "No paired devices yet.".to_owned()
                } else {
                    format!("{connected_count} of {paired_count} paired devices connected.")
                }
            }
            GatewayStatus::Failed(error) => error.clone(),
            GatewayStatus::Stopped => {
                "Connections and background keep-alive are paused.".to_owned()
            }
            GatewayStatus::Starting => "Starting embedded gateway…".to_owned(),
            GatewayStatus::Restarting => "Restarting embedded gateway…".to_owned(),
            GatewayStatus::Stopping => "Stopping embedded gateway…".to_owned(),
        };
        group.add(
            "",
            "Gateway status",
            &status_hint,
            &format!("runtime process service {state}"),
            actions().justify_end().child(ui.status_badge(state, color)),
        );

        let mut controls = actions().justify_end();
        if self.gateway_status.is_transitioning() {
            controls = controls.child(
                div()
                    .h(theme::BUTTON_HEIGHT)
                    .flex()
                    .items_center()
                    .child(ui.muted(format!("{state}…")).whitespace_nowrap()),
            );
        } else if self.gateway_status.is_running() {
            controls = controls
                .child(
                    ui.button(ButtonVariant::Secondary, "gateway-restart", "Restart")
                        .on_click(cx.listener(|_, _, _, _| GATEWAY.restart())),
                )
                .child(
                    ui.button(ButtonVariant::Secondary, "gateway-stop", "Stop")
                        .on_click(cx.listener(|_, _, _, _| GATEWAY.stop())),
                );
        } else {
            controls = controls.child(
                ui.button(ButtonVariant::Secondary, "gateway-start", "Start gateway")
                    .on_click(cx.listener(|_, _, _, _| GATEWAY.start())),
            );
        }
        group.add(
            "",
            "Gateway actions",
            "Start, stop, or restart the local background gateway.",
            "runtime process start stop restart",
            controls,
        );

        let bg_enabled = self.gateway_policy.background_service;
        group.setting(
            catalog::BACKGROUND_SERVICE,
            setting_toggle(
                ui,
                "gateway-background-service",
                bg_enabled,
                true,
                cx.listener(move |view, on, _, cx| {
                    view.change_gateway(GatewayChange::BackgroundService(*on), cx);
                }),
            ),
        );

        let keep_alive = self.gateway_policy.screen_off_keep_alive;
        group.setting(
            catalog::SCREEN_OFF_KEEP_ALIVE,
            setting_toggle(
                ui,
                "gateway-screen-off-keep-alive",
                keep_alive,
                bg_enabled,
                cx.listener(move |view, on, _, cx| {
                    view.change_gateway(GatewayChange::ScreenOffKeepAlive(*on), cx);
                }),
            ),
        );

        let unrestricted = self.battery_unrestricted;
        let (badge, badge_color, action_label) = if unrestricted {
            ("Unrestricted", ui.colors.success, "Manage")
        } else {
            ("Optimized", ui.colors.warning, "Allow")
        };
        group.add(
            "",
            "Battery optimization",
            "Current Android background power policy for Paxri.",
            "background doze power battery unrestricted keep alive",
            actions()
                .justify_end()
                .child(ui.status_badge(badge, badge_color)),
        );
        group.add(
            "",
            "Battery settings",
            "Allow unrestricted background activity so Android Doze does not pause the gateway.",
            "background doze power battery unrestricted keep alive settings",
            actions().justify_end().child(
                ui.button(
                    ButtonVariant::Secondary,
                    "battery-optimization",
                    action_label,
                )
                .on_click(cx.listener(|view, _, _, cx| {
                    if let Err(error) =
                        activity_action(&view.android, ActivityAction::OpenBatterySettings)
                    {
                        Toast::show(error, view.window, cx);
                    }
                })),
            ),
        );

        let toggle = ui
            .button(
                ButtonVariant::Ghost,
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
            .on_click(cx.listener(|view, _, _, cx| {
                view.gateway_details = !view.gateway_details;
                cx.notify();
            }));
        let diagnostics = group.add(
            "",
            "Gateway details",
            "Inspect the active relay, connection state, and configuration path.",
            "runtime diagnostics relay config path",
            toggle,
        );
        if self.gateway_details {
            let mut lines = Vec::new();
            let active = self.gateway_status.native().unwrap_or(&self.saved_native);
            let describe = |native: &paxri_config::Native| match native.configured_relays() {
                None => "Automatic public relays".to_owned(),
                Some([]) => "Disabled".to_owned(),
                Some(nodes) => nodes.iter().map(|u| u.as_str()).collect::<Vec<_>>().join(", "),
            };
            lines.push(format!("Active relays · {}", describe(active)));
            if self.saved_native.configured_relays() != active.configured_relays() {
                lines.push(format!("Pending relays (restart to apply) · {}", describe(&self.saved_native)));
            }
            lines.push(format!(
                "Foreground service · {}",
                if self.gateway_status.is_running() && self.gateway_policy.background_service {
                    "Active"
                } else {
                    "Inactive"
                }
            ));
            if let Ok(path) = config_path(self.data_dir.as_deref()) {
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

        if let Some(id) = self.gateway_status.device_id() {
            let full_id = id.to_owned();
            let prefix = paxri_config::peer_id::default_prefix(id).to_owned();
            group.add(
                "",
                "Device ID",
                "Copy the full identifier for this device.",
                "runtime identity",
                actions()
                    .justify_end()
                    .child(ui.muted(prefix).flex_none().whitespace_nowrap())
                    .child(
                        ui.button(ButtonVariant::Secondary, "copy-device-id", "Copy ID")
                            .on_click(cx.listener(move |view, _, _, cx| {
                                match gpui_mobile::packages::clipboard::set_text(&full_id) {
                                    Ok(()) => Toast::show("Device ID copied", view.window, cx),
                                    Err(error) => Toast::show(error, view.window, cx),
                                }
                            })),
                    ),
            );
        }

        group
    }

    pub(super) fn settings(
        &self,
        selected: Option<SettingsSection>,
        active: bool,
        ui: Ui,
        cx: &Context<Self>,
    ) -> AnyElement {
        if selected == Some(keybar::SECTION) {
            return self.keybar_editor(active, ui, cx).into_any_element();
        }
        if selected == Some(catalog::SHORTCUTS) {
            let view = cx.entity().downgrade();
            let change = move |change, _: &mut Window, cx: &mut App| {
                let _ = view.update(cx, |view, cx| view.change_gui(change, cx));
            };
            return self
                .settings_body(
                    (
                        ElementId::from("settings"),
                        SharedString::from(catalog::SHORTCUTS.title),
                    ),
                    Self::settings_column().child(
                        shortcuts::group(ui, cx, change).render_rows(ui),
                    ),
                    active,
                )
                .into_any_element();
        }
        let mut groups = Vec::new();
        if selected == Some(catalog::DEVICE) {
            groups.push(SettingsGroup::device(setting_field(
                self.name_input.clone(),
            )));
        } else if selected == Some(catalog::GATEWAY) {
            groups.push(self.gateway_settings(ui, cx));
        } else if selected == Some(catalog::PERMISSIONS) {
            let view = cx.weak_entity();
            groups.push(paxri_pages::settings::permissions::global_group(ui, Some(self.permissions.global), move |change, _, cx| {
                let _ = view.update(cx, |v, cx| v.change_permission(change, cx));
            }));
        } else if selected == Some(catalog::INTERFACE) {
            let mut appearance = SettingsGroup::new(catalog::APPEARANCE);
            let settings = theme::current(cx);
            appearance.setting(
                catalog::THEME,
                theme_cards(
                    ui,
                    settings.appearance,
                    cx.listener(|view, mode: &Appearance, _, cx| {
                        view.change_gui(GuiChange::Appearance(*mode), cx);
                    }),
                ),
            );
            let view = cx.entity().downgrade();
            let terminal = self.terminal_settings.group(ui, cx, move |change, _, cx| {
                let _ = view.update(cx, |view, cx| view.change_gui(change, cx));
            });
            groups.extend([appearance, terminal]);
        } else if selected == Some(catalog::NETWORK) {
            let mut network = SettingsGroup::new(catalog::NETWORK);
            self.node_editors.add_directory_row(&mut network);
            for (spec, editor) in [(catalog::RELAY_NODES, &self.node_editors.relays), (catalog::TURN_NODES, &self.node_editors.turn)] {
                network.setting(spec, div()).details = Some(editor.clone().into_any_element());
            }
            for (spec, value, change) in [
                (catalog::PROXY_BYPASS, self.saved_native.allow_proxy_bypass, NativeChange::AllowProxyBypass as fn(bool) -> NativeChange),
                (catalog::MULTI_INTERFACE, self.saved_native.allow_multi_interface, NativeChange::AllowMultiInterface),
                (catalog::TURN_ENABLED, self.saved_native.turn.enabled, NativeChange::TurnEnabled),
            ] {
                let view = cx.entity().downgrade();
                network.setting(spec, setting_toggle(ui, spec.key, value, true, move |on, _, cx| {
                    let _ = view.update(cx, |v, cx| v.change_native(change(*on), cx));
                }));
            }
            if self.gateway_status.native().is_some_and(|active| active.transport_changed(&self.saved_native)) {
                network.footer = Some(network_restart_hint(ui, true));
            }
            groups.push(network);
        } else if selected == Some(catalog::TERMINAL_CONTROLS) {
            let view = cx.entity().downgrade();
            let change = move |change, _: &mut Window, cx: &mut App| {
                let _ = view.update(cx, |view, cx| view.change_gui(change, cx));
            };
            groups.push(shortcuts::features_group(ui, cx, change));
        } else if selected == Some(catalog::ABOUT) {
            let android = self.android.clone();
            let window = self.window;
            groups.push(SettingsGroup::about(ui, &self.app_updates, cx, move |url, cx| {
                if let Err(error) = activity_action(&android, ActivityAction::OpenUrl(url)) {
                    Toast::show(error, window, cx);
                }
            }));
            groups.push(self.app_updates.preferences(ui, true, cx));
            groups.push(SettingsGroup::reset_app(ui, true,
                cx.listener(|this, _, _, cx| this.open_modal(Modal::ResetAppSettings, cx)),
            ));
        }
        let mut body = Self::settings_column().gap_3();
        if selected.is_none() {
            let categories = [catalog::DEVICE, catalog::GATEWAY, catalog::PERMISSIONS, catalog::NETWORK,
                catalog::INTERFACE, catalog::TERMINAL_CONTROLS, catalog::ABOUT]
                .into_iter()
                .map(|section| {
                    mobile_category_row(
                        ui,
                        section,
                        cx.listener(move |this, _, _, cx| {
                            this.navigate(Page::SettingsCategory(section), cx);
                            cx.notify();
                        }),
                    )
                });
            body = body.child(ui.card_list(categories));
        } else if let Some(section) = selected {
            let settings = SettingsPage { section, groups }.render(ui, SettingsLayout::Mobile);
            if section == catalog::TERMINAL_CONTROLS {
                let keys = mobile_category_row(
                    ui,
                    keybar::SECTION,
                    cx.listener(|v, _, _, cx| v.open_keybar(cx)),
                );
                let shortcuts = mobile_category_row(
                    ui,
                    catalog::SHORTCUTS,
                    cx.listener(|v, _, _, cx| {
                        v.navigate(Page::SettingsCategory(catalog::SHORTCUTS), cx);
                        cx.notify();
                    }),
                );
                body = body
                    .child(settings)
                    .child(ui.card_list([keys, shortcuts]));
            } else {
                body = body.child(settings);
            }
        }
        self.settings_body(
            (
                ElementId::from("settings"),
                SharedString::from(selected.map(|section| section.title).unwrap_or("categories")),
            ),
            body,
            active,
        )
        .into_any_element()
    }
}

impl paxri_pages::settings::updates::UpdateHost for Mobile {
    fn updates(&mut self) -> &mut paxri_pages::settings::updates::Updates { &mut self.app_updates }

    fn preference(&mut self, change: GuiChange, cx: &mut Context<Self>) {
        self.change_gui(change, cx);
    }

    fn announce(&self, message: String, cx: &mut Context<Self>) {
        Toast::show(message, self.window, cx);
    }

    fn install(&mut self, package: Arc<paxri_pages::settings::updates::Download>, cx: &mut Context<Self>) {
        use paxri_pages::settings::updates::Updates;
        if !self.sessions.is_empty() {
            Updates::install_finished(self, Some("Close terminal tabs before installing.".into()), cx);
            return;
        }
        // Keep the verified file alive while the system copies it into its install session.
        let android = self.android.clone();
        self.app_updates.installing_now();
        cx.notify();
        let worker = self.rt.spawn_blocking(move || {
            package.verify().map_err(|e| e.to_string())?;
            let path = package.path().to_str().ok_or("Invalid APK path")?;
            activity_action(&android, ActivityAction::InstallUpdate(path))
        });
        cx.spawn(async move |this, cx| {
            let result = worker.await.map_err(|e| e.to_string()).and_then(|r| r);
            let _ = this.update(cx, move |view, cx| {
                Updates::install_finished(view, result.err(), cx);
            });
        }).detach();
    }
}
