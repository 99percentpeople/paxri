//! Android exposes its permission directly. Check Termux access on demand via RUN_COMMAND.
use super::*;
use paxri_pages::settings::SettingsGroup;
use paxri_ui::{
    components::{ButtonVariant::{Ghost, Secondary}, Icon, ModalDialog},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Checking(i64),
    Granted,
    Disabled,
    StartFailed,
    Unverified,
}

impl Access {
    pub(super) fn complete(&mut self, id: i64, status: i32) {
        if *self == Self::Checking(id) {
            // Matches the result codes in TermuxCheck.java.
            *self = match status {
                1 => Self::Granted,
                2 => Self::Disabled,
                3 => Self::StartFailed,
                _ => Self::Unverified,
            };
        }
    }
}

impl Mobile {
    pub(super) fn open_termux_guide(&mut self, select: bool, cx: &mut Context<Self>) {
        self.open_modal(Modal::TermuxGuide { select, access: Access::Unverified }, cx);
        self.check_termux_access();
    }

    pub(super) fn check_termux_access(&mut self) {
        use std::sync::atomic::AtomicI64;
        static NEXT: AtomicI64 = AtomicI64::new(1);

        if !self.modal_motion.is_open() { return; }
        let Some(Modal::TermuxGuide { access, .. }) = &mut self.modal else { return; };
        if termux_state() != TermuxState::Granted {
            *access = Access::Unverified;
            return;
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        *access = if activity_action(&self.android, ActivityAction::CheckTermux(id)).is_ok() {
            Access::Checking(id)
        } else {
            Access::Unverified
        };
    }

    pub(super) fn add_termux_guide(group: &mut SettingsGroup, ui: Ui, cx: &Context<Self>) {
        let show = cx.listener(|this: &mut Self, _, _, cx| {
            this.open_termux_guide(false, cx);
        });
        let (description, action) = match termux_state() {
            TermuxState::Missing => ("Install Termux to use its shell and packages in Paxri.", "Install"),
            TermuxState::Unsupported => ("This version cannot run commands from Paxri.", "View versions"),
            TermuxState::NeedsPermission => ("Enable external commands in Termux and grant Paxri access.", "Set up"),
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
        &self, select: bool, access: Access, ui: Ui, cx: &Context<Self>,
        cancel: impl Fn(&mut Window, &mut App) + 'static,
    ) -> ModalDialog {
        let state = termux_state();
        let body = div().w_full().min_w_0().flex().flex_col().gap_2();
        if matches!(state, TermuxState::Missing | TermuxState::Unsupported) {
            let incompatible = state == TermuxState::Unsupported;
            let body = body
                .when(incompatible, |b| b.child(ui.alert(
                    "This installation lacks RUN_COMMAND. Back up Termux files before switching sources. Uninstalling erases them.",
                )))
                .child("Get Termux from F-Droid or the official GitHub releases.")
                .child(ui.muted("On GitHub, choose the Android 7+ arm64-v8a or universal APK. Open Termux once, then return here."));
            let visit = |url: &'static str| {
                let open = cx.listener(move |this: &mut Self, _: &(), w, cx| {
                    if !this.modal_motion.is_open() { return; }
                    this.dismiss_modal(Some(w), cx);
                    if let Err(e) = activity_action(&this.android, ActivityAction::OpenUrl(url)) {
                        Toast::show(e, this.window, cx);
                    }
                });
                move |w: &mut Window, cx: &mut App| open(&(), w, cx)
            };
            return ModalDialog::new(
                "termux-install", if incompatible { "Compatible Termux versions" } else { "Install Termux" },
                body, "F-Droid", visit(FDROID), cancel,
            ).secondary_action("GitHub", visit(GITHUB));
        }

        let granted = state == TermuxState::Granted;
        let copy = ui.button(Secondary, "copy-termux", "Copy command")
            .role(Role::Button).aria_label("Copy Termux command")
            .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                match gpui_mobile::packages::clipboard::set_text(ENABLE) {
                    Ok(()) => Toast::show("Command copied", this.window, cx),
                    Err(error) => Toast::show(error, this.window, cx),
                }
            }));
        let open = ui.button(Secondary, "open-termux", "Open Termux")
            .role(Role::Button).aria_label("Open Termux")
            .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                if let Err(e) = activity_action(&this.android, ActivityAction::OpenTermux) {
                    Toast::show(e, this.window, cx);
                }
            }));
        let enable_hint = "Copy the command, paste it in Termux and press Enter. It enables allow-external-apps for apps with the Termux permission.";
        let body = if granted {
            let row = |label: &'static str, status, color| {
                div().w_full().flex().items_center().justify_between().gap_2()
                    .child(div().text_role(TextRole::Label).child(label))
                    .child(ui.status_badge(status, color))
            };
            let (status, color) = match access {
                Access::Checking(_) => ("Checking…", ui.colors.muted_foreground),
                Access::Granted => ("Granted", ui.colors.success),
                Access::Disabled => ("Disabled", ui.colors.warning),
                Access::StartFailed => ("Start failed", ui.colors.warning),
                Access::Unverified => ("Unverified", ui.colors.warning),
            };
            let body = body
                .child(row("Android access", "Granted", ui.colors.success))
                .child(row("Termux access", status, color));
            match access {
                Access::Checking(_) => body,
                Access::Granted => body.child(ui.muted(
                    "Choose Termux as the default shell or run paxri shell --shell termux for one session.",
                )),
                Access::Disabled => body.child(ui.muted(enable_hint)).child(copy),
                Access::StartFailed => body.child(ui.muted(
                    "Android couldn’t start Termux. Allow Termux to start in the background, then return here to check again.",
                )).child(ui.button(Secondary, "termux-settings", "System settings")
                    .role(Role::Button).aria_label("Termux background start settings")
                    .on_click(cx.listener(|this: &mut Self, _, _, cx| {
                        if let Err(e) = activity_action(&this.android, ActivityAction::OpenTermuxSettings) {
                            Toast::show(e, this.window, cx);
                        }
                    }))),
                Access::Unverified => body.child(ui.muted(
                    "Couldn’t verify external commands. Open Termux and return here to check again.",
                )),
            }
        } else {
            body.child(div().text_role(TextRole::Label).child("1. Enable external commands"))
                .child(ui.muted(enable_hint))
                .child(div().flex().flex_wrap().gap_2().child(copy).child(open))
                .child(div().mt_2().text_role(TextRole::Label).child("2. Allow Paxri access"))
                .child(ui.muted("Return here and tap Allow access. Paxri and devices with Remote terminal access can run commands and access files in Termux."))
        };
        let confirm = cx.listener(move |this: &mut Self, _: &(), w, cx| {
            if !this.modal_motion.is_open() { return; }
            let action = if granted {
                ActivityAction::OpenTermux
            } else {
                this.dismiss_modal(Some(w), cx);
                ActivityAction::TermuxAccess(select)
            };
            if let Err(e) = activity_action(&this.android, action) {
                Toast::show(e, this.window, cx);
            }
        });
        ModalDialog::new(
            "termux-guide", if granted { "Termux help" } else { "Connect Termux" }, body,
            if granted { "Open Termux" } else { "Allow access" },
            move |w, cx| confirm(&(), w, cx), cancel,
        ).cancel_label(if granted { "Close" } else { "Cancel" })
    }
}
