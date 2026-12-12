//! The installed application and its release links, independent of gateway settings.
use super::{RowLayout, SettingsGroup, catalog, updates::{UpdateHost, Updates}};
use gpui::{prelude::*, *};
use paxri_config::gui::UpdateChannel;
use paxri_ui::components::{
    ButtonVariant::{Ghost, Secondary},
    Icon, ListItem, Ui, tooltip,
};
use std::sync::{Arc, LazyLock};

const DOWNLOADS: &str = "https://github.com/99percentpeople/paxri/releases/latest";
const DOWNLOAD_LABEL: &str = "View downloads";
const FULL_NAME: &str = "Peer Access eXchange & Remote Interconnect";
const DEV: &str = "https://github.com/99percentpeople/paxri/releases/tag/dev";
pub const RESET_TITLE: &str = "Reset app settings?";
pub const RESET_LABEL: &str = "Reset settings";

pub fn reset_body(ui: Ui) -> Div {
    let scope = if cfg!(target_os = "android") {
        "Reset appearance, updates, terminal settings, shortcuts and keyboard toolbar?"
    } else {
        "Reset appearance, updates, tab position, terminal settings and shortcuts?"
    };
    div().flex().flex_col().gap_2()
        .child(scope)
        .child(ui.muted("This enables remote clipboard access and clickable links."))
        .child(ui.muted("Your device identity, pairings, forwarding rules, gateway and network settings stay unchanged."))
}

fn app_icon() -> AnyElement {
    static LOGO: LazyLock<Arc<Image>> = LazyLock::new(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Svg,
            include_bytes!("../../../../assets/paxri.svg").to_vec(),
        ))
    });
    div()
        .id("about-logo")
        .flex_none()
        .size(px(48.))
        .tooltip(tooltip(FULL_NAME.into()))
        .child(img(LOGO.clone()).size_full())
        .into_any_element()
}

impl SettingsGroup {
    pub fn about<T: UpdateHost>(
        ui: Ui,
        updates: &Updates,
        cx: &Context<T>,
        open: impl Fn(&'static str, &mut App) + Clone + 'static,
    ) -> Self {
        let mut group = Self::new(catalog::ABOUT);
        let dev = paxri_ui::theme::current(cx).updates.channel == UpdateChannel::Dev;
        let downloads = if dev { DEV } else { DOWNLOADS };
        let (label, enabled) = updates.button();
        let action = ui
            .button(Secondary, "about-latest", label)
            .disabled(!enabled)
            .on_click(cx.listener(|host, _, _, cx| Updates::act(host, cx)));
        group
            .add(
                "",
                concat!("Version ", env!("CARGO_PKG_VERSION")),
                updates.hint(if dev { "Development builds" } else { "Stable releases" }),
                &format!("{FULL_NAME} installed version updates latest release {DOWNLOAD_LABEL}"),
                action,
            )
            .layout = RowLayout::WithIcon(app_icon());
        for (id, label, icon, keywords, url) in [
            (
                "about-changes",
                "Release notes",
                Icon::File,
                "changelog view changes",
                "https://github.com/99percentpeople/paxri/blob/main/CHANGELOG.md",
            ),
            (
                "about-downloads",
                DOWNLOAD_LABEL,
                Icon::Globe,
                "manual installation",
                downloads,
            ),
            (
                "about-guide",
                "User guide",
                Icon::Book,
                "help documentation",
                "https://github.com/99percentpeople/paxri/blob/main/docs/usage.md",
            ),
            (
                "about-project",
                "GitHub repository",
                Icon::Code,
                "project source code",
                "https://github.com/99percentpeople/paxri",
            ),
        ] {
            let open = open.clone();
            let item = ListItem::new(label).leading(icon.draw(16.)).trailing(
                div()
                    .flex()
                    .text_color(rgb(ui.colors.muted_foreground))
                    .child(Icon::ArrowUpRight.draw(15.)),
            );
            let link = ui
                .button(Ghost, id, item)
                .row()
                .role(Role::Button)
                .aria_label(label)
                .on_click(move |_, _, cx| open(url, cx));
            group.add("", label, "", keywords, link).layout = RowLayout::Action;
        }

        group
    }

    pub fn reset_app(
        ui: Ui,
        can_reset: bool,
        reset: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let mut group = Self::new(catalog::ABOUT);
        group.id = "reset-app-settings";
        let spec = if can_reset {
            catalog::RESET_APP
        } else {
            catalog::RESET_APP.description("Update the gateway to reset app settings.")
        };
        let button = ui
            .button(Secondary, "reset-app", "Reset…")
            .disabled(!can_reset);
        group.setting(
            spec,
            button.when(can_reset, |button| button.on_click(reset)),
        );
        group
    }
}
