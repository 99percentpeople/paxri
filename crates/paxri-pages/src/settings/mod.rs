//! Configuration sections and rows shared by the desktop and mobile settings screens.
pub mod about;
pub mod updates;
pub mod catalog;
pub mod relays;
pub mod permissions;
pub mod controls;
pub mod terminal;
pub mod shortcuts;
use paxri_ui::components::{ButtonVariant, Disclosure, Icon, Ui, actions, row};
use paxri_ui::theme::{
    BADGE_RADIUS, CONTROL_RADIUS, PANEL_RADIUS, SPACE_1, SPACE_2, SPACE_3, SPACE_4, TextRole, TypographyExt,
};
use catalog::page_for;
use gpui::{prelude::*, *};

pub const MAX_WIDTH: Pixels = px(840.);

pub fn network_restart_hint(ui: Ui, user_managed: bool) -> AnyElement {
    let message = if user_managed {
        "Open Settings → Gateway and choose Restart to apply your network changes."
    } else {
        "Restart the gateway through its service manager to apply your network changes."
    };
    ui.caption(message).pb(SPACE_4).into_any_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsLayout {
    Desktop,
    Mobile,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTable {
    Root,
    Named(&'static str),
    Terminal,
    About,
}

impl SettingsTable {
    pub fn heading_label(self) -> Option<SharedString> {
        matches!(self, Self::Named(_)).then(|| self.label())
    }

    pub fn label(self) -> SharedString {
        match self {
            Self::Root => "Top level".into(),
            Self::Named(name) => format!("[{name}]").into(),
            Self::Terminal => "Terminal".into(),
            Self::About => "About".into(),
        }
    }

    pub fn top_level(self) -> Self {
        match self {
            Self::Named(path) => Self::Named(path.split_once('.').map_or(path, |(name, _)| name)),
            table => table,
        }
    }

    fn path(self, key: &str) -> Option<String> {
        if key.is_empty() {
            return None;
        }
        match self {
            Self::Root => Some(key.to_owned()),
            Self::Named(table) => Some(format!("{table}.{key}")),
            Self::Terminal | Self::About => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SettingsSection {
    pub table: SettingsTable,
    pub title: &'static str,
    pub icon: Icon,
}

impl SettingsSection {
    pub const fn new(table: SettingsTable, title: &'static str, icon: Icon) -> Self {
        Self { table, title, icon }
    }
}

#[derive(Clone, Copy)]
pub struct SettingSpec {
    pub key: &'static str,
    title: &'static str,
    description: &'static str,
    keywords: &'static str,
}

impl SettingSpec {
    pub fn description(mut self, description: &'static str) -> Self {
        self.description = description;
        self
    }

    pub const fn new(
        key: &'static str,
        title: &'static str,
        description: &'static str,
        keywords: &'static str,
    ) -> Self {
        Self {
            key,
            title,
            description,
            keywords,
        }
    }
}

enum RowLayout {
    Preference,
    WithIcon(AnyElement),
    Action,
}

pub struct SettingRow {
    title: SharedString,
    description: SharedString,
    path: Option<String>,
    search: String,
    control: AnyElement,
    layout: RowLayout,
    details: Option<AnyElement>,
    subsection: Option<&'static str>,
}

impl SettingRow {
    fn render(self, ui: Ui) -> Div {
        if matches!(self.layout, RowLayout::Action) {
            // The button paints its own hover and focus states inside the card.
            return div().min_w_0().flex_none().mx(-SPACE_2).py(SPACE_1).child(self.control);
        }
        let title = actions()
            .child(
                div()
                    .min_w_0()
                    .text_role(TextRole::Subtitle)
                    .child(self.title),
            )
            .when_some(self.path, |d, path| {
                d.child(
                    div()
                        .min_w_0()
                        .rounded(BADGE_RADIUS)
                        .bg(rgb(ui.colors.accent.background))
                        .px(px(5.))
                        .py(px(1.))
                        .child(ui.caption(path).min_w_0()),
                )
            });
        let copy = div()
            .min_w_0()
            .max_w_full()
            .flex_1()
            .flex_basis(px(260.))
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .child(title)
            .when(!self.description.is_empty(), |d| {
                d.child(ui.muted(self.description))
            });

        let copy = if let RowLayout::WithIcon(icon) = self.layout {
            div()
                .min_w_0()
                .flex_1()
                .flex_basis(px(260.))
                .flex()
                .items_center()
                .gap(SPACE_3)
                .child(icon)
                .child(copy.flex_basis(px(0.)))
        } else {
            copy
        };
        let control = div()
            .min_w_0()
            .max_w_full()
            .flex_initial()
            .flex()
            .justify_end()
            .ml_auto();
        let header = row()
            .w_full()
            .gap_x(SPACE_3)
            .gap_y(SPACE_2)
            .child(copy)
            .child(control.child(self.control));
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .py(if cfg!(target_os = "android") {
                SPACE_3
            } else {
                px(14.)
            })
            .child(header)
            .children(self.details)
    }

    pub fn set_details(&mut self, details: impl IntoElement) {
        self.details = Some(
            div()
                .w_full()
                .min_w_0()
                .mt(SPACE_3)
                .flex()
                .flex_col()
                .child(details)
                .into_any_element(),
        );
    }
}

pub struct SettingsGroup {
    pub section: SettingsSection,
    id: &'static str,
    heading_action: Option<(String, AnyElement)>,
    rows: Vec<SettingRow>,
    pub notice: Option<AnyElement>,
    pub footer: Option<AnyElement>,
}

impl SettingsGroup {
    pub fn device(name_field: impl IntoElement) -> Self {
        let mut group = Self::new(catalog::DEVICE);
        group.setting(catalog::DEVICE_NAME, name_field);
        group
    }

    pub fn new(section: SettingsSection) -> Self {
        Self {
            section,
            id: section.title,
            heading_action: None,
            rows: Vec::new(),
            notice: None,
            footer: None,
        }
    }

    /// Configure one preference once; both the view and the search index use its descriptor.
    pub fn setting(&mut self, spec: SettingSpec, control: impl IntoElement) -> &mut SettingRow {
        self.add(
            spec.key,
            spec.title,
            spec.description,
            spec.keywords,
            control,
        )
    }

    pub fn grouped_setting(
        &mut self,
        heading: &'static str,
        spec: SettingSpec,
        control: impl IntoElement,
    ) {
        let row = self.setting(spec, control);
        row.subsection = Some(heading);
        row.search.push(' ');
        row.search.push_str(&heading.to_lowercase());
    }

    /// A form field displayed like a preference, without a configuration path.
    pub fn field(&mut self, title: impl Into<SharedString>, control: impl IntoElement) {
        self.add("", title, "", "", controls::setting_field(control));
    }

    pub fn gateway_details(
        &mut self,
        ui: Ui,
        details: &Disclosure,
        description: &'static str,
        keywords: &str,
        cx: &App,
        lines: impl FnOnce() -> Vec<String>,
    ) {
        let label = if details.is_open(cx) { "Hide details" } else { "Show details" };
        let toggle = ui.button(
            ButtonVariant::Ghost,
            "gateway-details",
            div().flex().items_center().gap(SPACE_2).child(details.chevron(16., cx)).child(label),
        );
        let row = self.add("", "Gateway details", description, keywords, details.trigger(toggle, cx));
        row.details = details.body(cx, || {
            div().pt(SPACE_3).child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .p(SPACE_3)
                    .rounded(CONTROL_RADIUS)
                    .bg(rgb(ui.colors.card))
                    .children(lines().into_iter().map(|line| ui.muted(line))),
            )
        }).map(IntoElement::into_any_element);
    }

    pub fn add(
        &mut self,
        key: &str,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
        keywords: &str,
        control: impl IntoElement,
    ) -> &mut SettingRow {
        let title = title.into();
        let description = description.into();
        let path = self.section.table.path(key);
        let search = format!(
            "{} {} {} {title} {description} {keywords}",
            self.section.title,
            self.section.table.label(),
            path.as_deref().unwrap_or_default()
        )
        .to_lowercase();
        self.rows.push_mut(SettingRow {
            title,
            description,
            path,
            search,
            control: control.into_any_element(),
            layout: RowLayout::Preference,
            details: None,
            subsection: None,
        })
    }

    /// Keep the action searchable even when the list has no entries.
    pub fn heading_action(&mut self, label: &str, keywords: &str, control: impl IntoElement) {
        let search = format!("{} {} {label} {keywords}", self.section.title, self.section.table.label());
        self.heading_action = Some((search.to_lowercase(), control.into_any_element()));
    }

    pub fn len(&self) -> usize {
        self.rows.len() + usize::from(self.heading_action.is_some())
    }

    pub fn filter(&mut self, words: &[&str]) {
        let matches = |search: &str| words.iter().all(|word| search.contains(*word));
        self.rows.retain(|row| matches(&row.search));
        self.heading_action = self.heading_action.take().filter(|(search, _)| matches(search));
    }

    pub fn render_rows(self, ui: Ui) -> impl IntoElement {
        let section = self.section;
        self.render(ui, section)
    }

    fn render(self, ui: Ui, page: SettingsSection) -> impl IntoElement {
        let section_needs_title =
            self.section.title != page.title || self.section.table != page.table;
        let mut section = div()
            .id((ElementId::from("settings-table"), self.id))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(SPACE_2)
            .when(section_needs_title || self.heading_action.is_some(), |body| {
                let heading = actions()
                    .when(section_needs_title, |heading| {
                        heading.child(div().text_role(TextRole::Subtitle).child(self.section.title))
                    })
                    .when(self.section.table != page.table, |heading| {
                        heading.child(ui.caption(self.section.table.label()))
                    });
                if let Some((_, action)) = self.heading_action {
                    body.child(
                        div().w_full().flex().items_center().gap(SPACE_2).px_1()
                            .child(heading.flex_1().min_w_0())
                            .child(action),
                    )
                } else {
                    body.child(heading.px_1())
                }
            })
            .children(self.notice);
        if !self.rows.is_empty() {
            let mut card = div()
                .w_full()
                .min_w_0()
                .flex_none()
                .flex()
                .flex_col()
                .rounded(PANEL_RADIUS)
                .border_1()
                .border_color(rgb(ui.colors.border))
                .bg(rgb(ui.colors.card))
                .px(px(if cfg!(target_os = "android") { 14. } else { 16. }));
            let mut last_subsection = None;
            for (index, row) in self.rows.into_iter().enumerate() {
                if index > 0 {
                    card = card.child(ui.separator());
                }
                if let Some(heading) = row.subsection
                    && last_subsection != Some(heading)
                {
                    card = card.child(
                        div()
                            .pt(SPACE_3)
                            .child(ui.caption(heading).font_weight(FontWeight::SEMIBOLD)),
                    );
                }
                last_subsection = row.subsection;
                card = card.child(row.render(ui));
            }
            section = section.child(card);
        }
        section.when_some(self.footer, |section, footer| {
            section.child(div().pt(SPACE_1).child(footer))
        })
    }
}

pub struct SettingsPage {
    pub section: SettingsSection,
    pub groups: Vec<SettingsGroup>,
}

impl SettingsPage {
    pub fn collect(groups: Vec<SettingsGroup>) -> Vec<Self> {
        let mut pages: Vec<Self> = Vec::new();
        for group in groups {
            let section = page_for(group.section);
            if let Some(page) = pages
                .iter_mut()
                .find(|page| page.section.table == section.table)
            {
                page.groups.push(group);
            } else {
                pages.push(Self {
                    section,
                    groups: vec![group],
                });
            }
        }
        pages
    }

    pub fn filter(&mut self, query: &str) {
        let heading =
            format!("{} {}", self.section.title, self.section.table.label()).to_lowercase();
        let words: Vec<_> = query
            .split_whitespace()
            .filter(|w| !heading.contains(w))
            .collect();
        for group in &mut self.groups {
            group.filter(&words);
        }
        self.groups.retain(|group| group.len() > 0);
    }

    pub fn count(&self) -> usize {
        self.groups.iter().map(SettingsGroup::len).sum()
    }

    pub fn render(self, ui: Ui, layout: SettingsLayout) -> Div {
        let section = self.section;
        let title = actions()
            .child(
                div()
                    .text_role(TextRole::PageTitle)
                    .child(section.title),
            )
            .when_some(section.table.heading_label(), |heading, label| {
                heading.child(ui.caption(label))
            });
        let mut body = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(SPACE_4)
            .when(layout == SettingsLayout::Desktop, |body| body.child(title));
        for group in self.groups {
            body = body.child(group.render(ui, section));
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::{catalog, SettingSpec, SettingsGroup, SettingsTable};

    #[test]
    fn terminal_groups_follow_their_page_and_keep_their_configuration_paths() {
        use super::SettingsPage;
        let mut sessions = SettingsGroup::new(catalog::SESSIONS);
        sessions.setting(catalog::SHELL, gpui::Empty);
        let mut profiles = SettingsGroup::new(catalog::SHELL_PROFILES);
        profiles.add("", "Work", "/opt/tools/zsh", "", gpui::Empty);
        sessions.setting(catalog::SESSION_KEEP_ALIVE, gpui::Empty);
        let mut appearance = SettingsGroup::new(catalog::TERMINAL_APPEARANCE);
        appearance.setting(catalog::FONT_SIZE, gpui::Empty);
        let mut pages = SettingsPage::collect(vec![
            SettingsGroup::new(catalog::GATEWAY),
            appearance,
            sessions,
            profiles,
            SettingsGroup::new(catalog::FEATURES),
            SettingsGroup::new(catalog::FORWARDING),
            SettingsGroup::new(catalog::SHORTCUTS),
        ]);
        assert_eq!(pages.len(), 3);
        assert!(pages[0].section == catalog::GATEWAY);
        assert!(pages[1].section == catalog::INTERFACE);
        assert!(pages[2].section == catalog::TERMINAL);
        assert_eq!(pages[2].groups.len(), 5);
        assert!(pages[2].section.table.heading_label().is_none());
        pages[1].filter("interface gui.terminal.font_size");
        assert_eq!(pages[1].count(), 1);
        pages[2].filter("terminal gateway.");
        assert_eq!(pages[2].count(), 3);
        let rows = &pages[2].groups[0].rows;
        assert_eq!(rows[0].path.as_deref(), Some("gateway.shell"));
        assert_eq!(rows[1].path.as_deref(), Some("gateway.session_keep_alive"));
        pages[2].filter("terminal gateway.shell_profiles work zsh");
        assert_eq!(pages[2].count(), 1);
        assert!(pages[2].groups[0].section == catalog::SHELL_PROFILES);
    }

    #[test]
    fn empty_profile_list_keeps_its_searchable_heading_action() {
        let mut group = SettingsGroup::new(catalog::SHELL_PROFILES);
        group.heading_action("Add shell profile", "custom shell executable path", gpui::Empty);
        let mut pages = super::SettingsPage::collect(vec![group]);
        let page = &mut pages[0];
        page.filter("terminal add gateway.shell_profiles");
        assert_eq!(page.count(), 1);
        assert!(page.groups[0].rows.is_empty());
        page.filter("unrelated");
        assert!(page.groups.is_empty());
    }

    #[test]
    fn about_has_no_configuration_table() {
        assert!(catalog::page_for(catalog::ABOUT) == catalog::ABOUT);
        assert!(catalog::ABOUT.table.heading_label().is_none());
        assert!(catalog::ABOUT.table.path("version").is_none());
    }

    #[test]
    fn settings_search_indexes_toml_paths_and_rendered_descriptions() {
        let mut group = SettingsGroup::new(catalog::NETWORK);
        group.setting(catalog::PROXY_BYPASS, gpui::Empty);
        group.setting(catalog::MULTI_INTERFACE, gpui::Empty);
        group.setting(
            SettingSpec::new("upnp", "Allow UPnP", "Discover a router.", ""),
            gpui::Empty,
        );
        group.filter(&["network", "[network]", "vpn", "network.allow_proxy_bypass"]);
        assert_eq!(group.len(), 1);
        group.filter(&["blink"]);
        assert_eq!(group.len(), 0);
        let mut multi = SettingsGroup::new(catalog::NETWORK);
        multi.setting(catalog::PROXY_BYPASS, gpui::Empty);
        multi.setting(catalog::MULTI_INTERFACE, gpui::Empty);
        multi.filter(&["multi", "cellular", "network.allow_multi_interface"]);
        assert_eq!(multi.len(), 1);
        assert_eq!(
            SettingsTable::Root.path("device_name").as_deref(),
            Some("device_name")
        );
        assert!(catalog::GATEWAY.table.path("").is_none());
    }
}
