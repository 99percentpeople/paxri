use super::{SettingSpec, SettingsGroup, catalog, controls::setting_toggle};
use crate::devices::{detail_header, detail_indent, detail_link};
use gpui::{prelude::*, *};
use paxri_config::permissions::{Change, Permissions, Policy, Setting};
use paxri_ui::{
    components::{Icon, Ui},
    theme::{SPACE_3, TextRole, TypographyExt},
};

fn options(p: Permissions) -> impl Iterator<Item = (SettingSpec, bool, fn(bool) -> Setting)> {
    [
        #[cfg(target_os = "android")]
        (catalog::ANDROID_SHELL, p.android_shell, Setting::AndroidShell as fn(bool) -> Setting),
        #[cfg(target_os = "android")]
        (catalog::TERMUX, p.termux, Setting::Termux as fn(bool) -> Setting),
        #[cfg(not(target_os = "android"))]
        (catalog::COMMANDS, p.commands, Setting::Commands as fn(bool) -> Setting),
        (catalog::PORT_FORWARDING, p.port_forwarding, Setting::PortForwarding as fn(bool) -> Setting),
    ].into_iter()
}

pub fn global_group(
    ui: Ui,
    global: Option<Permissions>,
    change: impl Fn(Change, &mut Window, &mut App) + Clone + 'static,
) -> SettingsGroup {
    let mut group = SettingsGroup::new(catalog::PERMISSIONS);
    let Some(global) = global else {
        group.add("", "Access unavailable", "Update the gateway to manage permissions.", "", div());
        return group;
    };
    for (spec, value, setting) in options(global) {
        let change = change.clone();
        group.grouped_setting(
            "Global permissions",
            spec,
            setting_toggle(ui, spec.key, value, true, move |v, w, cx| {
                change(Change { device: None, setting: setting(*v) }, w, cx)
            }),
        );
    }
    group
}

pub fn device_card(
    ui: Ui,
    policy: &Policy,
    id: &str,
    change: impl Fn(Change, &mut Window, &mut App) + Clone + 'static,
    open_global: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let id = id.to_ascii_lowercase();
    let custom = policy.devices.get(&id);
    let toggle = |key, on, setting: fn(bool) -> Setting| {
        let device = id.clone();
        let change = change.clone();
        ui.switch(key, on, move |v, w, cx| {
            change(Change { device: Some(device.clone()), setting: setting(*v) }, w, cx)
        })
    };
    let link = detail_link(
        ui,
        "open-global-permissions",
        if custom.is_some() { "Global permissions" } else { "Using global permissions" },
    )
    .aria_label("Open global permissions")
    .on_click(move |_, w, cx| open_global(w, cx));
    let header = detail_header(
        ui,
        Icon::ShieldCheck,
        "Custom permissions",
        link,
        toggle("custom-permissions", custom.is_some(), |on| Setting::Inherit(!on)),
    );
    let mut rows = vec![header];
    for (spec, value, setting) in options(custom.copied().unwrap_or(policy.global)) {
        rows.push(div().w_full().min_w_0().flex().items_center().gap(SPACE_3)
            .py_1().pl(detail_indent()).pr_1()
            .child(div().min_w_0().flex_1().text_role(TextRole::Subtitle).child(spec.title))
            .child(toggle(spec.key, value, setting).disabled(custom.is_none())));
    }
    ui.card_list(rows).id((ElementId::from("device-permissions"), SharedString::from(id)))
}
