use super::settings_catalog as catalog;
use crate::components::SettingsGroup;
use crate::{
    Dashboard,
    components::{ButtonVariant::Secondary, Ui, row},
    theme,
};
use gpui::{prelude::*, *};
use paxri_client::gateway::Action;
use paxri_config::NativeChange;
use paxri_control::Command;
use paxri_ui::settings::NetworkOverview;

impl Dashboard {
    pub(super) fn network_overview(&self, ui: Ui) -> SettingsGroup {
        let Some(status) = &self.status else { return NetworkOverview::default().group(ui) };
        let relays = status.relays.as_ref();
        let peers = status.peer_connections.as_ref().map(|all| {
            all.iter().map(|(alias, paths)| (status.peer_display_name(alias), paths.as_slice())).collect()
        });
        NetworkOverview {
            peers,
            relays: relays.map(|r| r.nodes.as_slice()),
            directory: relays.and_then(|r| r.directory.as_ref()),
            configured_turn: relays.and_then(|r| r.turn_urls.as_deref()),
            turn_enabled: status.turn.as_ref().map(|turn| turn.enabled),
            turn_probes: status.turn.as_ref().and_then(|turn| turn.probes.as_ref()),
        }.group(ui)
    }

    pub(crate) fn commit_relay_url(&mut self, cx: &mut Context<Self>) {
        if self.status.as_ref().is_some_and(|s| s.native.is_none()) {
            return;
        }
        if let Some(url) = self.relay_field.changed_value(cx) {
            self.send(
                Command::SetNative {
                    change: NativeChange::RelayUrl((!url.is_empty()).then_some(url)),
                },
                cx,
            );
        }
    }

    pub(super) fn network_settings(&self, ui: Ui, cx: &Context<Self>) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::NETWORK);
        let mut notice = div().flex().flex_col().items_start().gap_2();
        let legacy = self.status.as_ref().filter(|s| s.native.is_none());
        if let Some(status) = legacy {
            notice = notice.child(
                ui.muted("This gateway must be updated before network settings can be changed."),
            );
            notice = if status.user_managed {
                notice.child(
                    ui.button(
                        Secondary,
                        "upgrade-network-gateway",
                        "Restart with this version",
                    )
                    .on_click(cx.listener(|v, _, _, cx| v.manage(Action::Restart, cx))),
                )
            } else {
                notice.child(ui.muted("Update it through the service manager."))
            };
        }
        let settings = self
            .status
            .as_ref()
            .and_then(|s| s.native.as_ref())
            .or(self.profile_native.as_ref());
        let Some(settings) = settings else {
            group.notice = Some(
                notice
                    .child(
                        ui.muted("Network settings appear when a node configuration is available."),
                    )
                    .into_any_element(),
            );
            return group;
        };

        if legacy.is_some() {
            group.notice = Some(notice.into_any_element());
        }
        let bypass_supported = self.status.as_ref().is_none_or(|s| s.adaptive_proxy_bypass);
        for (spec, enabled, change) in [
            (
                catalog::UPNP,
                settings.upnp,
                NativeChange::Upnp as fn(bool) -> NativeChange,
            ),
            (
                catalog::PROXY_BYPASS,
                settings.allow_proxy_bypass,
                NativeChange::AllowProxyBypass,
            ),
        ] {
            let control = ui.setting_toggle(
                spec.key,
                enabled,
                legacy.is_none() && (spec.key != catalog::PROXY_BYPASS.key || bypass_supported),
                cx.listener(move |v, on, _, cx| {
                    v.send(
                        Command::SetNative {
                            change: change(*on),
                        },
                        cx,
                    );
                }),
            );
            let spec = if spec.key == catalog::PROXY_BYPASS.key && !bypass_supported {
                spec.description("Update the gateway to compare proxy and direct paths.")
            } else { spec };
            group.setting(spec, control);
        }

        let directories_supported = self.status.as_ref().is_none_or(|s| s.relays.as_ref().is_some_and(|r| r.directory.is_some()));
        if directories_supported {
            self.node_editors.add_directory_row(&mut group, ui, cx);
        }
        if self.status.as_ref().is_none_or(|s| s.relays.is_some()) {
            group.setting(catalog::RELAY_NODES, div()).details = Some(self.node_editors.relays.clone().into_any_element());
        } else {
            let control = if legacy.is_some() {
                let label = settings.relay_url.as_ref().map_or("Automatic public relay", |url| url.as_str());
                ui.muted(label.to_owned()).text_right()
            } else {
                self.relay_field.render()
            };
            group.setting(catalog::RELAY, control);
        }
        if directories_supported {
            group.setting(catalog::TURN_NODES, div()).details = Some(self.node_editors.turn.clone().into_any_element());
        }
        if let Some(enabled) = self.status.as_ref().map_or(Some(settings.turn.enabled),
            |s| s.turn.as_ref().map(|turn| turn.enabled)) {
            let view = cx.entity().downgrade();
            group.setting(catalog::TURN_ENABLED, ui.setting_toggle("turn-enabled", enabled, true, move |on, _, cx| {
                let _ = view.update(cx, |v, cx| v.send(Command::SetNative { change: NativeChange::TurnEnabled(*on) }, cx));
            }));
        } else if legacy.is_none() {
            group.notice = Some(ui.muted("Update the gateway to edit TURN settings.").into_any_element());
        }
        if let Some(status) = &self.status
            && status.network_restart_required
        {
            let message = if status.user_managed {
                "Restart the gateway to apply saved changes."
            } else {
                "Restart the gateway through its service manager to apply saved changes."
            };
            let mut note = row().w_full().child(ui.muted(message));
            if status.user_managed {
                note = note.child(
                    ui.button(Secondary, "apply-network", "Restart gateway")
                        .on_click(cx.listener(|v, _, _, cx| v.manage(Action::Restart, cx))),
                );
            }
            group.footer = Some(note.into_any_element());
        } else {
            group.footer = Some(
                ui.caption("Directory changes apply immediately. Restart the gateway after changing transport settings.")
                    .pt(theme::SPACE_1)
                    .into_any_element(),
            );
        }
        group
    }
}
