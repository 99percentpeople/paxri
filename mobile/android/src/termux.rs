//! Show the last application-wide permission check without launching a command on open.
use super::*;
use paxri_config::{shell::Shell, startup::GatewayChange};
use paxri_pages::platform_permissions::TermuxAccess as Access;
use paxri_pages::settings::SettingsGroup;
use paxri_ui::{
    components::{ButtonVariant::{Ghost, Primary, Secondary}, Icon, actions, row},
    theme::{TextRole, TypographyExt},
};

const FDROID: &str = "https://f-droid.org/en/packages/com.termux/";
const GITHUB: &str = "https://github.com/termux/termux-app/releases";

// Keep comments and unrelated properties intact. Run in a subshell so the user's cwd is unchanged.
const ENABLE: &str = concat!(
    r#"(mkdir -p "$HOME/.termux" && cd "$HOME/.termux" && "#,
    r#"touch termux.properties && "#,
    r#"if grep -Eq '^[[:space:]]*allow-external-apps[[:space:]]*[:=]' termux.properties; then "#,
    r#"sed -i 's/^[[:space:]]*allow-external-apps[[:space:]]*[:=].*/allow-external-apps=true/' termux.properties; "#,
    r#"else printf '\nallow-external-apps=true\n' >> termux.properties; fi && termux-reload-settings)"#,
);

impl Mobile {
    pub(super) fn open_termux_guide(&mut self, select: bool, cx: &mut Context<Self>) {
        self.navigate(Page::TermuxGuide { select }, cx);
        cx.notify();
    }

    pub(super) fn add_termux_guide(group: &mut SettingsGroup, ui: Ui, cx: &Context<Self>) {
        let show = cx.listener(|this: &mut Self, _, _, cx| {
            this.open_termux_guide(false, cx);
        });
        let permissions = cx.global::<PlatformPermissions>();
        let (description, action) = match permissions.termux {
            TermuxState::Missing => ("Install Termux to use its shell and packages in Paxri.", "Install"),
            TermuxState::Unsupported => ("This version cannot run commands from Paxri.", "View versions"),
            TermuxState::NeedsPermission => ("Enable external commands in Termux and grant Paxri access.", "Set up"),
            TermuxState::Granted if permissions.termux_access == Access::Disabled => {
                ("Termux has disabled external commands.", "Fix access")
            }
            TermuxState::Granted if permissions.termux_access == Access::StartFailed => {
                ("Android couldn’t start Termux in the background.", "Fix access")
            }
            TermuxState::Granted => {
                let label = "Termux help";
                let help = ui.icon_button(Ghost, "termux-help", Icon::Info, label)
                    .touch_icon().role(Role::Button).aria_label(label).on_click(show);
                group.heading_action(label, "termux external commands permission", help);
                return;
            }
        };
        group.add(
            "", "Termux", description, "android termux shell access install permission",
            ui.button(Secondary, "termux-access", action)
                .role(Role::Button).aria_label(format!("{action} Termux")).on_click(show),
        );
    }

    pub(super) fn termux_guide(
        &self, select: bool, active: bool, ui: Ui, cx: &Context<Self>,
    ) -> AnyElement {
        let permissions = cx.global::<PlatformPermissions>();
        let button = |variant, id: &'static str, label: &'static str, action: ActivityAction<'static>| {
            ui.button(variant, id, label)
                .role(Role::Button).aria_label(label)
                .on_click(cx.listener(move |this: &mut Self, _, _, cx| {
                    if let Err(error) = activity_action(&this.android, action) {
                        Toast::show(error, this.window, cx);
                    }
                }))
        };
        let step = |title: &'static str, badge: Option<Div>, description: &'static str| {
            div().w_full().min_w_0().flex_none().flex().flex_col().p_4().gap_2()
                .child(row().w_full()
                    .child(div().text_role(TextRole::Subtitle).child(title))
                    .children(badge))
                .child(ui.muted(description))
        };
        let mut body = Self::settings_column().gap_3();
        if matches!(permissions.termux, TermuxState::Missing | TermuxState::Unsupported) {
            if permissions.termux == TermuxState::Unsupported {
                body = body.child(ui.alert(
                    "This version lacks RUN_COMMAND. Back up your Termux files before switching sources. Uninstalling Termux erases them.",
                ));
            }
            body = body.child(ui.card_list([
                step("① Install Termux", None,
                    "Use F-Droid or the official GitHub releases. On GitHub, choose the Android 7+ arm64-v8a or universal APK.")
                    .child(actions()
                        .child(button(Primary, "termux-fdroid", "F-Droid", ActivityAction::OpenUrl(FDROID)))
                        .child(button(Secondary, "termux-github", "GitHub", ActivityAction::OpenUrl(GITHUB)))),
                step("② Open Termux once", None,
                    "Wait for Termux to finish installing its tools and show the shell prompt."),
                step("③ Return to Paxri", None,
                    "Come back to this page to enable external commands and grant Android access."),
            ]));
        } else {
            let granted = permissions.termux == TermuxState::Granted;
            let access = permissions.termux_access;
            let enable = "Copy the command, open Termux, paste it and press Enter. This enables allow-external-apps for apps with the Termux permission.";
            let (status, color, hint) = if !granted {
                ("Not checked", ui.colors.muted_foreground, enable)
            } else {
                match access {
                    Access::Checking(_) => ("Checking…", ui.colors.muted_foreground,
                        "Checking whether Termux accepts external commands."),
                    Access::Granted => ("Granted", ui.colors.success,
                        "Termux accepts commands from Paxri."),
                    Access::Disabled => ("Disabled", ui.colors.warning, enable),
                    Access::StartFailed => ("Start failed", ui.colors.warning,
                        "Allow Termux to start in the background in Android settings, then return here."),
                    Access::Unverified => ("Unverified", ui.colors.warning,
                        "Open Termux and return here to check external commands again."),
                }
            };
            let mut termux = step("① Termux access", Some(ui.status_badge(status, color)), hint);
            if !granted || access == Access::Disabled {
                let copy = ui.button(Primary, "copy-termux", "Copy command")
                    .role(Role::Button).aria_label("Copy Termux command")
                    .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                        match gpui_mobile::packages::clipboard::set_text(ENABLE) {
                            Ok(()) => Toast::show("Command copied", this.window, cx),
                            Err(error) => Toast::show(error, this.window, cx),
                        }
                    }));
                termux = termux.child(actions().child(copy)
                    .child(button(Secondary, "open-termux", "Open Termux", ActivityAction::OpenTermux)));
            } else if access == Access::StartFailed {
                termux = termux.child(button(Secondary, "termux-settings", "System settings", ActivityAction::OpenTermuxSettings));
            } else if !matches!(access, Access::Checking(_)) {
                termux = termux.child(button(Secondary, "open-termux", "Open Termux", ActivityAction::OpenTermux));
            }

            let android = if granted {
                step("② Android access", Some(ui.status_badge("Granted", ui.colors.success)),
                    "Android allows Paxri to run commands in Termux.")
            } else {
                step("② Android access", Some(ui.status_badge("Required", ui.colors.warning)),
                    "Return to Paxri and allow access. Devices with Remote terminal access can also run commands and access files in Termux.")
                    .child(button(Primary, "allow-termux", "Allow access", ActivityAction::TermuxAccess(select)))
            };
            let ready = granted && access == Access::Granted;
            let shell = if self.gateway_policy.shell == Shell::Termux {
                let hint = if ready {
                    "Termux is your default shell. Open a new session on this device to use it."
                } else {
                    "Termux is already selected. Complete both access steps to use it."
                };
                step("③ Default shell", Some(ui.status_badge("Selected", ui.colors.success)), hint)
            } else if ready {
                step("③ Default shell", Some(ui.status_badge("Optional", ui.colors.muted_foreground)),
                    "Use Termux for new sessions or run paxri shell --shell termux for one session.")
                    .child(ui.button(Primary, "termux-default", "Set as default")
                        .role(Role::Button).aria_label("Set Termux as the default shell")
                        .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                            this.change_gateway(GatewayChange::Shell(Shell::Termux), cx);
                        })))
            } else {
                step("③ Default shell", Some(ui.status_badge("Optional", ui.colors.muted_foreground)),
                    "Once both access steps are complete, you can set Termux as the default for new sessions.")
            };
            body = body.child(ui.card_list([termux, android, shell]));
        }
        self.settings_body("termux-guide", body, active).into_any_element()
    }
}
