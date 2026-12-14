use crate::{
    Dashboard,
    components::{ButtonVariant, Dialog, DialogContent, DialogMode, DialogSuccess, SettingsGroup, Ui},
};
use gpui::{prelude::*, App, Context, Window, px, size};
use paxri_config::shell::{Shell, ShellProfiles};
use paxri_pages::settings::terminal::{ShellAction, ShellForm};
use paxri_config::startup::GatewayChange;
use paxri_control::{Command, GuiChange};

impl Dashboard {
    pub(super) fn change_terminal_setting(&mut self, change: GuiChange, cx: &mut Context<Self>) {
        self.send(Command::SetGui { change }, cx);
    }

    pub(super) fn terminal_appearance(&self, ui: Ui, cx: &Context<Self>) -> SettingsGroup {
        let view = cx.entity().downgrade();
        let ratios = self.status.as_ref().is_none_or(|status| status.terminal_ratios.is_some());
        self.settings_editor.terminal.appearance_group(
            ui, cx, ratios,
            move |change, _, cx: &mut App| {
                let _ = view.update(cx, |view, cx| view.change_terminal_setting(change, cx));
            },
        )
    }

    pub(super) fn shell_settings(&self) -> Option<(&Shell, Option<&ShellProfiles>)> {
        match &self.status {
            Some(status) => status.default_shell.as_ref().map(|shell| (shell, status.shell_profiles.as_ref())),
            None => Some((&self.default_shell, Some(&self.shell_profiles))),
        }
    }

    pub(super) fn terminal_sessions_settings(&self, ui: Ui, cx: &Context<Self>) -> SettingsGroup {
        self.settings_editor.terminal.sessions_group(
            ui, cx, self.shell_settings(), self.session_keep_alive,
            cx.listener(|view, change: &GatewayChange, _, cx| {
                view.send(Command::SetGateway { change: change.clone() }, cx);
            }),
            cx.listener(Self::open_shell_form),
        )
    }

    pub(super) fn open_shell_form(
        &mut self,
        action: &ShellAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dashboard = cx.entity();
        let form = cx.new(|cx| {
            cx.observe(&dashboard, |_, _, cx| cx.notify()).detach();
            ShellForm::new(action.clone(), cx)
        });
        let focus = form.read(cx).initial_focus(cx);
        Dialog::open(
            window, cx, DialogMode::Modal, action.title(), size(px(480.), px(320.)),
            form, focus,
            move |form, ui, cx| {
                let view = dashboard.read(cx);
                let Some((current, profiles)) = view.shell_settings() else {
                    return DialogContent::new(ui.alert("Shell settings are unavailable."), "Close");
                };
                let (variant, label) = if form.deleting() {
                    (ButtonVariant::Destructive, "Delete")
                } else {
                    (ButtonVariant::Primary, "Save")
                };
                let target = dashboard.clone();
                let save = ui.button(variant, "save-shell", label)
                    .disabled(view.saving || form.command(profiles, cx).is_err())
                    .on_click(cx.listener(move |form, _, window, cx| {
                        let Some((_, profiles)) = target.read(cx).shell_settings() else { return };
                        let Ok(change) = form.command(profiles, cx) else { return };
                        target.update(cx, |view, cx| {
                            view.send_from_dialog(Command::SetGateway { change }, window, DialogSuccess::Close, cx);
                        });
                    }));
                DialogContent::new(form.body(current, profiles, ui, cx), "Cancel").action(save)
            },
        );
    }
}
