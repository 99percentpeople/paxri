//! Detect installed shells off the UI thread. Drafts stay local until Save.
use super::{Input, SettingsGroup, Shell, Ui, catalog, setting_field};
use gpui::{prelude::*, *};
use paxri_config::{
    shell::{ShellProfile, ShellProfiles},
    startup::GatewayChange,
};
use paxri_ui::{
    components::{ButtonVariant, Icon, Select},
    theme::{PANEL_RADIUS, SPACE_2, SPACE_4},
};
use std::{path::Path, rc::Rc, time::Duration};

pub(super) type Change = Rc<dyn Fn(&GatewayChange, &mut Window, &mut App)>;

#[derive(Clone)]
pub enum ShellAction {
    Add,
    Custom { initial: Option<String>, save_profile: bool },
    Edit(ShellProfile),
    Delete(ShellProfile),
}

impl ShellAction {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Add => "Add shell profile",
            Self::Custom { .. } => "Custom shell",
            Self::Edit(_) => "Edit shell profile",
            Self::Delete(_) => "Delete shell profile?",
        }
    }
}

fn menu_label(shell: &Shell) -> String {
    if let Shell::Custom(path) = shell {
        let path = Path::new(path);
        if let (Some(name), Some(parent)) = (path.file_name(), path.parent()) {
            return format!("{} · {}", name.to_string_lossy(), parent.display());
        }
    }
    shell.label().to_owned()
}

// Older selections may refer to the Android default by its detected path.
// A named profile is still an explicit choice, even when it uses that path.
#[cfg(any(target_os = "android", test))]
fn android_selection(current: &Shell, saved: bool) -> &Shell {
    match current {
        Shell::Sh => &Shell::Default,
        Shell::Custom(path) if !saved && path == paxri_config::shell::ANDROID_DEFAULT_SHELL => &Shell::Default,
        _ => current,
    }
}

pub(super) struct ShellPicker {
    choices: Vec<Shell>,
    unavailable: Option<Shell>,
    discovery: Option<Task<()>>,
}

impl ShellPicker {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let mut picker = Self {
            choices: vec![Shell::Default],
            unavailable: None,
            discovery: None,
        };
        picker.scan(Shell::Default, cx);
        picker
    }

    fn scan(&mut self, current: Shell, cx: &mut Context<Self>) {
        let scan = cx.background_executor().spawn(async move {
            let choices = Shell::available();
            let missing = (!current.is_available()).then_some(current);
            (choices, missing)
        });
        self.discovery = Some(cx.spawn(async move |this, cx| {
            let (choices, missing) = scan.await;
            let _ = this.update(cx, |editor, cx| {
                editor.choices = choices;
                editor.unavailable = missing;
                cx.notify();
            });
        }));
    }

    pub(super) fn add(
        editor: &Entity<Self>,
        group: &mut SettingsGroup,
        (current, profiles): (&Shell, Option<&ShellProfiles>),
        change: Change,
        open: impl Fn(&ShellAction, &mut Window, &mut App) + 'static,
        ui: Ui,
        cx: &App,
    ) {
        let state = editor.read(cx);
        let saved = |shell: &Shell| {
            matches!(shell, Shell::Custom(path)
            if profiles.is_some_and(|items| items.values().any(|value| value == path)))
        };
        #[cfg(target_os = "android")]
        let current = android_selection(current, saved(current));
        let mut picker = Select::new("terminal-shell", Some(current.clone()), {
            let initial = match current {
                Shell::Custom(path) if !saved(current) => Some(path.clone()),
                _ => None,
            };
            let save_profile = profiles.is_some();
            move |choice: &Option<Shell>, window, cx| {
                if let Some(shell) = choice {
                    change(&GatewayChange::Shell(shell.clone()), window, cx);
                } else {
                    open(&ShellAction::Custom { initial: initial.clone(), save_profile }, window, cx);
                }
            }
        })
        .on_open({
            let current = current.clone();
            let editor = editor.clone();
            move |_, cx| editor.update(cx, |e, cx| e.scan(current.clone(), cx))
        });
        picker = picker.option(Some(Shell::Default), Shell::Default.label().to_owned());
        if let Some(profiles) = profiles {
            for (name, path) in profiles {
                picker = picker.option(Some(Shell::Custom(path.clone())), name.clone());
            }
        }
        for choice in &state.choices {
            if choice != &Shell::Default && !saved(choice) {
                picker = picker.option(Some(choice.clone()), menu_label(choice));
            }
        }
        if !state.choices.contains(current) && !saved(current) {
            picker = picker.option(Some(current.clone()), menu_label(current));
        }
        let picker = picker.option(None, "Custom path…");
        let row = group.setting(catalog::SHELL, setting_field(picker));
        if state.unavailable.as_ref() == Some(current) {
            row.set_details(ui.alert("Shell unavailable. New sessions use the system default."));
        } else if let Shell::Custom(path) = current
            && !saved(current)
        {
            row.set_details(ui.muted(path.clone()));
        }
    }
}

pub fn profiles_group(
    ui: Ui,
    current: &Shell,
    profiles: &ShellProfiles,
    open: impl Fn(&ShellAction, &mut Window, &mut App) + 'static,
) -> SettingsGroup {
    use super::super::RowLayout;
    use paxri_ui::components::tooltip;

    let mut group = SettingsGroup::new(catalog::SHELL_PROFILES);
    if profiles.is_empty() {
        group.notice = Some(
            div()
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .text_center()
                .gap(SPACE_2)
                .p(SPACE_4)
                .rounded(PANEL_RADIUS)
                .border_1()
                .border_dashed()
                .border_color(rgb(ui.colors.input_border))
                .text_color(rgb(ui.colors.muted_foreground))
                .child(Icon::Terminal.draw(24.))
                .child(ui.muted("No shell profiles yet"))
                .into_any_element(),
        );
    }
    let open = Rc::new(open);
    for (i, (name, path)) in profiles.iter().enumerate() {
        let active = matches!(current, Shell::Custom(p) if p == path);
        let mut row = div()
            .w_full().min_w_0().flex().items_center().gap_1().px_2().py_1()
            .child(
                div().flex_1().min_w_0().flex().flex_col().gap_1()
                    .child(div().truncate().child(name.clone()))
                    .child(ui.muted(path.clone()).truncate())
                    .id(("shell-profile", i))
                    .tooltip(tooltip(path.clone().into())),
            )
            .when(active, |row| row.child(ui.caption("Default").flex_none()));
        for (id, icon, title, delete) in [
            ("edit-shell", Icon::Pencil, "Edit", false),
            ("delete-shell", Icon::Trash, "Delete", true),
        ] {
            let profile = ShellProfile { name: name.clone(), path: path.clone() };
            let action = if delete { ShellAction::Delete(profile) } else { ShellAction::Edit(profile) };
            let open = open.clone();
            let label = format!("{title} {name}");
            row = row.child(
                ui.icon_button(ButtonVariant::Ghost, (id, i), icon, label.clone())
                    .aria_label(label)
                    .on_click(move |_, w, cx| open(&action, w, cx)),
            );
        }
        group.add("", name.clone(), path.clone(), "shell executable path", row).layout = RowLayout::Action;
    }
    let label = "Add shell profile";
    let add = ui.icon_button(ButtonVariant::Secondary, "add-shell-profile", Icon::Plus, label)
        .touch_icon()
        .role(Role::Button)
        .aria_label(label)
        .on_click(move |_, w, cx| open(&ShellAction::Add, w, cx));
    group.heading_action(label, "custom shell executable path", add);
    group
}

/// Each dialog or mobile editor owns its inputs and pending validation.
pub struct ShellForm {
    pub name: Entity<Input>,
    pub input: Entity<Input>,
    action: ShellAction,
    draft: String,
    checked: Option<Result<Shell, &'static str>>,
    validation: Option<Task<()>>,
}

impl ShellForm {
    pub fn new(action: ShellAction, cx: &mut Context<Self>) -> Self {
        let (name, path) = match &action {
            ShellAction::Edit(old) => (old.name.as_str(), old.path.as_str()),
            ShellAction::Custom { initial: Some(path), .. } => ("", path.as_str()),
            _ => ("", ""),
        };
        let name = Input::new(name, "Defaults to the file name", cx);
        let input = Input::new(path, "Absolute path to executable", cx);
        cx.observe(&name, |_, _, cx| cx.notify()).detach();
        cx.observe(&input, |form, input, cx| {
            let path = input.read(cx).text().to_owned();
            if form.draft != path {
                form.check(path, cx);
            }
        }).detach();
        let path = path.to_owned();
        let mut form = Self {
            name, input, action, draft: String::new(), checked: None, validation: None,
        };
        if !path.is_empty() {
            form.check(path, cx);
        }
        form
    }

    pub fn title(&self) -> &'static str {
        self.action.title()
    }

    pub fn deleting(&self) -> bool {
        matches!(self.action, ShellAction::Delete(_))
    }

    fn uses_profile(&self) -> bool {
        !matches!(self.action, ShellAction::Custom { save_profile: false, .. })
    }

    pub fn initial_focus(&self, cx: &App) -> Option<FocusHandle> {
        match self.action {
            ShellAction::Delete(_) => None,
            ShellAction::Custom { .. } => Some(self.input.read(cx).focus_handle(cx)),
            _ => Some(self.name.read(cx).focus_handle(cx)),
        }
    }

    fn check(&mut self, path: String, cx: &mut Context<Self>) {
        self.draft = path.clone();
        self.checked = None;
        self.validation = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let result = cx
                .background_executor()
                .spawn(async move {
                    let shell = Shell::custom(path)?;
                    if !shell.is_available() {
                        return Err("File not found or not executable on this device.");
                    }
                    Ok(shell)
                })
                .await;
            let _ = this.update(cx, |editor, cx| {
                editor.checked = Some(result);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn profile(&self, cx: &App) -> ShellProfile {
        let name = self.name.read(cx).text().trim();
        let path = self.input.read(cx).text();
        let name = if name.is_empty() {
            Path::new(path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
        } else {
            name
        };
        ShellProfile {
            name: name.to_owned(),
            path: path.to_owned(),
        }
    }

    /// Re-evaluate on submit so a click cannot save an older validated path.
    pub fn command(&self, profiles: Option<&ShellProfiles>, cx: &App) -> Result<GatewayChange, &'static str> {
        let previous = match &self.action {
            ShellAction::Edit(old) | ShellAction::Delete(old) => {
                if profiles.and_then(|p| p.get(&old.name)) != Some(&old.path) {
                    return Err("This profile changed elsewhere. Reopen it to continue.");
                }
                Some(old.clone())
            }
            _ => None,
        };
        if self.deleting() {
            return Ok(GatewayChange::ShellProfile { previous, profile: None, select: false });
        }
        if self.draft.is_empty() {
            return Err("Enter a full path without quotes or arguments.");
        }
        if self.input.read(cx).text() != self.draft {
            return Err("Checking path…");
        }
        let shell = self.checked.as_ref().ok_or("Checking path…")?.as_ref().map_err(|e| *e)?;
        if !self.uses_profile() {
            return Ok(GatewayChange::Shell(shell.clone()));
        }
        let profile = self.profile(cx);
        profile.validate(profiles.ok_or("Shell profiles are unavailable.")?, previous.as_ref())?;
        Ok(GatewayChange::ShellProfile {
            previous,
            profile: Some(profile),
            select: matches!(self.action, ShellAction::Custom { .. }),
        })
    }

    fn fields(&self) -> impl Iterator<Item = (&'static str, Entity<Input>)> {
        self.uses_profile()
            .then(|| ("Profile name", self.name.clone()))
            .into_iter()
            .chain([("Shell path", self.input.clone())])
    }

    fn feedback(&self, profiles: Option<&ShellProfiles>, ui: Ui, cx: &App) -> Div {
        match self.command(profiles, cx) {
            Ok(GatewayChange::ShellProfile { select: true, .. }) =>
                ui.muted("Save and use as the default shell."),
            Ok(_) => ui.muted("Executable found."),
            Err(message) if self.draft.is_empty() || self.checked.is_none() => ui.muted(message),
            Err(error) => ui.alert(error),
        }
    }

    pub fn settings_group(&self, profiles: &ShellProfiles, ui: Ui, cx: &App) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::SHELL_EDITOR);
        for (label, input) in self.fields() {
            group.field(label, input);
        }
        group.footer = Some(div().px_1().child(self.feedback(Some(profiles), ui, cx)).into_any_element());
        group
    }

    pub fn body(&self, current: &Shell, profiles: Option<&ShellProfiles>, ui: Ui, cx: &App) -> Div {
        if let ShellAction::Delete(old) = &self.action {
            return match self.command(profiles, cx) {
                Ok(_) => Self::delete_body(old, current, ui),
                Err(error) => ui.alert(error),
            };
        }
        div().w_full().min_w_0().flex().flex_col().gap_3()
            .children(self.fields().map(|(label, input)| ui.labeled(label, input).flex_none()))
            .child(self.feedback(profiles, ui, cx))
    }

    pub fn delete_body(old: &ShellProfile, current: &Shell, ui: Ui) -> Div {
        let active = matches!(current, Shell::Custom(path) if path == &old.path);
        div().flex().flex_col().gap(SPACE_2)
            .child(div().truncate().child(old.name.clone()))
            .child(ui.muted(old.path.clone()).truncate())
            .when(active, |d| d.child(ui.muted("New sessions will use the system default.")))
    }
}

#[cfg(test)]
mod tests {
    use super::{Shell, android_selection};

    #[test]
    fn android_default_path_uses_one_menu_entry_and_preserves_profiles() {
        let system = Shell::Custom("/system/bin/sh".into());
        assert_eq!(android_selection(&system, false), &Shell::Default);
        assert_eq!(android_selection(&Shell::Sh, false), &Shell::Default);
        assert_eq!(android_selection(&system, true), &system);
        let other = Shell::Custom("/other/bin/sh".into());
        assert_eq!(android_selection(&other, false), &other);
        assert_eq!(android_selection(&Shell::BusyBox, false), &Shell::BusyBox);
    }
}
