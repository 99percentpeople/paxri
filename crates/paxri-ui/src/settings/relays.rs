//! Shared multi-select editors for directory sources, native relays and TURN servers.
use super::{SettingsGroup, catalog};
use crate::components::{
    ButtonVariant, DropdownContent, DropdownState, Icon, Ui, input::Input, tooltip,
};
use crate::theme::{CONTROL_RADIUS, SPACE_1, SPACE_2, TextRole, TypographyExt};
use gpui::{prelude::*, *};
use paxri_config::{
    NativeChange, Url,
    nodes::{DirectoryStatus, NodeList, TurnEndpoint, TurnTransport, default_relay_urls, default_sources},
    relay_url_key,
};
use paxri_core::connection::RelayNodeStatus;

pub struct RefreshDirectories;
pub struct NodeEditors {
    pub sources: Entity<NodeEditor>,
    pub relays: Entity<NodeEditor>,
    pub turn: Entity<NodeEditor>,
}

impl NodeEditors {
    pub fn new(cx: &mut App) -> Self {
        Self {
            sources: NodeEditor::new(NodeList::Sources, default_sources(), cx),
            relays: NodeEditor::new(NodeList::Relays, default_relay_urls(), cx),
            turn: NodeEditor::new(NodeList::Turn, vec![], cx),
        }
    }
    pub fn get(&self, list: NodeList) -> &Entity<NodeEditor> {
        match list {
            NodeList::Sources => &self.sources,
            NodeList::Relays => &self.relays,
            NodeList::Turn => &self.turn,
        }
    }
    pub fn all(&self) -> [&Entity<NodeEditor>; 3] {
        [&self.sources, &self.relays, &self.turn]
    }
    pub fn add_directory_row(&self, group: &mut SettingsGroup, ui: Ui, cx: &App) {
        let sources = self.sources.read(cx);
        let running = sources
            .directory
            .as_ref()
            .map(|d| d.sources.as_slice())
            .unwrap_or_default();
        let fetching = running.iter().any(|s| s.fetching);
        let enabled = !fetching && !running.is_empty() && !sources.selected().is_empty();
        let editor = self.sources.clone();
        let refresh = ui
            .button(
                ButtonVariant::Secondary,
                "refresh-directories",
                if fetching {
                    "Refreshing…"
                } else {
                    "Refresh now"
                },
            )
            .icon(Icon::Refresh)
            .disabled(!enabled)
            .when(enabled, |button| {
                button.on_click(move |_, _, cx| {
                    editor.update(cx, |_, cx| cx.emit(RefreshDirectories))
                })
            });
        group.setting(catalog::NODE_DIRECTORIES, refresh).details =
            Some(self.sources.clone().into_any_element());
    }

    pub fn sync(
        &self,
        sources: Option<&[Url]>,
        relays: Option<&[Url]>,
        turn: Option<&[Url]>,
        nodes: Option<&[RelayNodeStatus]>,
        directory: Option<&DirectoryStatus>,
        cx: &mut App,
    ) {
        for (editor, saved) in [
            (&self.sources, sources),
            (&self.relays, relays),
            (&self.turn, turn),
        ] {
            editor.update(cx, |e, cx| e.sync(saved, nodes, directory, cx));
        }
    }
}
pub struct NodeEditor {
    list: NodeList,
    fixed: Vec<Url>,
    defaults: Vec<Url>,
    pub input: Entity<Input>,
    selection: Selection,
    directory: Option<DirectoryStatus>,
    running_relays: Vec<Url>,
    error: Option<String>,
}

impl EventEmitter<NativeChange> for NodeEditor {}
impl EventEmitter<RefreshDirectories> for NodeEditor {}

// Each group serializes compare-and-swap writes. Further clicks edit the visible
// selection while the previous write is in flight, including a reset to automatic.
#[derive(Default)]
struct Selection {
    saved: Option<Vec<Url>>,
    desired: Option<Vec<Url>>,
    in_flight: Option<Option<Vec<Url>>>,
}

impl Selection {
    fn set_url(
        &mut self,
        list: NodeList,
        defaults: &[Url],
        url: &Url,
        checked: bool,
    ) -> Result<(), String> {
        let current = self.desired.as_deref().unwrap_or(defaults);
        let key = list.key(url);
        let position = current.iter().position(|u| list.key(u) == key);
        if checked == position.is_some() {
            return Ok(());
        }
        let mut selected = current.to_vec();
        if let Some(index) = position {
            selected.remove(index);
        } else {
            // Keep the directory's spelling when a typed URL matches a known server.
            selected.push(
                defaults
                    .iter()
                    .find(|u| list.key(u) == key)
                    .unwrap_or(url)
                    .clone(),
            );
        }
        list.validate(&selected)?;
        self.desired = Some(selected);
        Ok(())
    }

    fn sync(&mut self, saved: Option<&[Url]>) -> bool {
        if self.saved.as_deref() == saved {
            return false;
        }
        self.saved = saved.map(<[_]>::to_vec);
        if self.in_flight.is_none() {
            self.desired.clone_from(&self.saved);
        }
        true
    }

    fn next(&mut self, list: NodeList) -> Option<NativeChange> {
        if self.in_flight.is_some() || self.desired == self.saved {
            return None;
        }
        self.in_flight = Some(self.desired.clone());
        let expected = self.saved.clone();
        let urls = self.desired.clone();
        Some(match list {
            NodeList::Relays => NativeChange::RelayUrls { expected, urls },
            list => NativeChange::NodeUrls {
                list,
                expected,
                urls,
            },
        })
    }

    fn finish(&mut self, ok: bool) {
        if let Some(sent) = self.in_flight.take() {
            if ok {
                self.saved = sent;
            } else {
                self.desired.clone_from(&self.saved);
            }
        }
    }
}

pub(super) struct NodeLabel {
    pub(super) title: String,
    pub(super) transport: Option<&'static str>,
}

impl NodeLabel {
    pub(super) fn new(url: &Url) -> Self {
        if let Ok(server) = TurnEndpoint::parse(url) {
            let transport = match server.transport {
                TurnTransport::Udp => "UDP",
                TurnTransport::Tcp => "TCP",
                TurnTransport::Tls => "TLS",
            };
            return Self {
                title: format!("{}:{}", server.host, server.port),
                transport: Some(transport),
            };
        }
        let key = relay_url_key(url);
        let address = url.as_str().trim_end_matches('/');
        let title = if key.path() == "/"
            && key.query().is_none()
            && key.port().is_none()
            && key.scheme() == "https"
        {
            match key.host_str() {
                Some("use1-1.relay.n0.iroh.link") => "US East",
                Some("usw1-1.relay.n0.iroh.link") => "US West",
                Some("euc1-1.relay.n0.iroh.link") => "Europe",
                Some("aps1-1.relay.n0.iroh.link") => "Asia Pacific",
                _ => address,
            }
        } else {
            address
        };
        Self {
            title: title.to_owned(),
            transport: None,
        }
    }

    fn matches(&self, url: &Url, query: &str) -> bool {
        let title = self.title.to_ascii_lowercase();
        if let Some(transport) = self.transport {
            // A turns: URI can include transport=tcp while its visible transport is TLS.
            if matches!(query, "udp" | "tcp" | "tls") {
                return transport.eq_ignore_ascii_case(query);
            }
            let transport = transport.to_ascii_lowercase();
            if query
                .split_whitespace()
                .all(|word| title.contains(word) || transport.contains(word))
            {
                return true;
            }
        }
        title.contains(query) || url.as_str().to_ascii_lowercase().contains(query)
    }

    fn render(self, ui: Ui) -> Div {
        let title = div().min_w_0().truncate().child(self.title);
        let Some(transport) = self.transport else {
            return title;
        };
        div()
            .min_w_0()
            .flex()
            .items_center()
            .gap(SPACE_2)
            .child(title.flex_grow(1.).text_ellipsis_middle())
            .child(ui.caption(transport).flex_none())
    }
}

struct Choices {
    matches: Vec<Url>,
    custom: Option<Url>,
}

fn choices(list: NodeList, available: impl IntoIterator<Item = Url>, query: &str) -> Choices {
    let mut custom = list.parse(query.trim()).ok();
    let query = query.trim().to_ascii_lowercase();
    let mut seen = std::collections::BTreeSet::new();
    let mut matches = Vec::new();
    for url in available {
        let key = list.key(&url);
        if !seen.insert(key.clone()) {
            continue;
        }
        if custom.as_ref().is_some_and(|u| list.key(u) == key) {
            custom = None;
            matches.insert(0, url);
        } else if query.is_empty() || NodeLabel::new(&url).matches(&url, &query) {
            matches.push(url);
        }
    }
    Choices { matches, custom }
}

impl NodeEditor {
    pub fn new(list: NodeList, defaults: Vec<Url>, cx: &mut App) -> Entity<Self> {
        let input = Input::embedded("Filter or add URL…", cx);
        cx.new(|cx| {
            let mut query = String::new();
            cx.observe(&input, move |_: &mut Self, field, cx| {
                let text = field.read(cx).text();
                if query != text {
                    query = text.to_owned();
                    cx.notify();
                }
            })
            .detach();
            Self {
                list,
                input,
                fixed: defaults.clone(),
                defaults,
                selection: Selection::default(),
                running_relays: Vec::new(),
                directory: None,
                error: None,
            }
        })
    }

    pub fn sync(
        &mut self,
        configured: Option<&[Url]>,
        nodes: Option<&[RelayNodeStatus]>,
        directory: Option<&DirectoryStatus>,
        cx: &mut Context<Self>,
    ) {
        if self.selection.sync(configured) {
            cx.notify();
        }
        if self.directory.as_ref() != directory {
            self.directory = directory.cloned();
            self.defaults.clone_from(&self.fixed);
            if let Some(directory) = directory {
                self.list.extend(
                    &mut self.defaults,
                    match self.list {
                        NodeList::Sources => &[],
                        NodeList::Relays => &directory.relays,
                        NodeList::Turn => &directory.turn,
                    },
                );
            }
            cx.notify();
        }
        let running = nodes.unwrap_or_default().iter().map(|node| &node.url);
        if self.list == NodeList::Relays && !self.running_relays.iter().eq(running.clone()) {
            self.running_relays = running.cloned().collect();
            cx.notify();
        }
    }

    fn selected(&self) -> &[Url] {
        self.selection.desired.as_deref().unwrap_or(&self.defaults)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if let Some(change) = self.selection.next(self.list) {
            cx.emit(change);
        }
        cx.notify();
    }

    pub fn finish(&mut self, result: &Result<(), String>, cx: &mut Context<Self>) {
        self.selection.finish(result.is_ok());
        self.error = result.as_ref().err().cloned();
        self.save(cx);
    }

    fn set_selected(&mut self, url: &Url, checked: bool, cx: &mut Context<Self>) {
        if let Err(error) = self
            .selection
            .set_url(self.list, &self.defaults, url, checked)
        {
            self.error = Some(error);
            cx.notify();
            return;
        }
        self.error = None;
        self.input.update(cx, |field, cx| field.set_text("", cx));
        self.save(cx);
    }

    fn toggle(&mut self, url: &Url, cx: &mut Context<Self>) {
        let key = self.list.key(url);
        let checked = self.selected().iter().any(|u| self.list.key(u) == key);
        self.set_selected(url, !checked, cx);
    }

    fn submit_input(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim();
        if let Ok(url) = self.list.parse(query) {
            self.set_selected(&url, true, cx);
        } else if !query.is_empty()
            && let Some(url) = self.choices(query).matches.first()
        {
            self.toggle(url, cx);
        }
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.selection.desired = None;
        self.error = None;
        self.save(cx);
    }

    fn choices(&self, query: &str) -> Choices {
        let candidates = self
            .defaults
            .iter()
            .chain(self.selected())
            .chain(&self.running_relays);
        choices(self.list, candidates.cloned(), query)
    }

    fn options(&self, ui: Ui, cx: &Context<Self>) -> DropdownContent {
        let query = self.input.read(cx).text().trim();
        let choices = self.choices(query);
        let mut menu = DropdownContent::new();
        if choices.custom.is_none() && choices.matches.is_empty() {
            menu = menu.hint(if query.is_empty() {
                "No suggested servers".into()
            } else if query.contains(':') {
                self.list.parse(query).unwrap_err()
            } else {
                "No matching servers".into()
            });
        }
        if let Some(url) = choices.custom {
            let editor = cx.entity();
            menu = menu.item(
                "add-custom",
                div().truncate().child(format!("Add “{query}”")),
                move |_, cx| {
                    editor.update(cx, |e, cx| e.set_selected(&url, true, cx));
                },
            );
        }
        for (i, url) in choices.matches.into_iter().enumerate() {
            let key = self.list.key(&url);
            let checked = self.selected().iter().any(|u| self.list.key(u) == key);
            let label = NodeLabel::new(&url);
            let hint = url.to_string();
            let accessible_name = match label.transport {
                Some(transport) => format!("{} ({transport})", label.title),
                None => label.title.clone(),
            };
            let option = div()
                .flex()
                .items_center()
                .w_full()
                .min_w_0()
                .gap(SPACE_2)
                .child(
                    div()
                        .w(px(16.))
                        .flex_none()
                        .when(checked, |check| check.child(Icon::Check.draw(14.))),
                )
                .child(label.render(ui).flex_1());
            let editor = cx.entity();
            menu = menu.item(
                ("node-option", i),
                option
                    .id(("node-label", i))
                    .role(Role::ListBoxOption)
                    .aria_selected(checked)
                    .aria_label(accessible_name)
                    .tooltip(tooltip(hint.into())),
                move |_, cx| editor.update(cx, |e, cx| e.toggle(&url, cx)),
            );
        }
        if query.is_empty() && self.selection.desired.is_some() {
            let editor = cx.entity();
            menu = menu.separator().item("reset-nodes", "Reset", move |_, cx| {
                editor.update(cx, Self::reset)
            });
        }
        menu
    }
}

impl Render for NodeEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = Ui::new(window, cx);
        let menu = DropdownState::for_input(&self.input, window, cx);
        let open = menu.read(cx).is_open();
        let focused = self.input.focus_handle(cx).is_focused(window);
        let mut tags = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(SPACE_1);
        for (i, url) in self.selected().iter().enumerate() {
            let url = url.clone();
            let remove = div()
                .id(("remove-node", i))
                .size(px(if cfg!(target_os = "android") {
                    26.
                } else {
                    20.
                }))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(CONTROL_RADIUS)
                .cursor_pointer()
                .hover(|s| s.bg(rgb(ui.colors.accent.background)))
                .role(Role::Button)
                .aria_label(format!("Remove {url}"))
                .child(Icon::Close.draw(11.))
                .on_click(cx.listener({
                    let url = url.clone();
                    move |v, event: &ClickEvent, _, cx| {
                        if event.standard_click() {
                            v.set_selected(&url, false, cx);
                        }
                    }
                }));
            tags = tags.child(
                div()
                    .id(("node-tag", i))
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .items_center()
                    .rounded(SPACE_1)
                    .pl(SPACE_2)
                    .bg(rgb(ui.colors.secondary.background))
                    .text_role(TextRole::Label)
                    .child(NodeLabel::new(&url).render(ui).max_w(px(360.)))
                    .child(remove)
                    .tooltip(tooltip(url.to_string().into())),
            );
        }
        tags = tags.child(div().flex_1().min_w(px(122.)).child(self.input.clone()));
        let field = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap(SPACE_1)
            .rounded(CONTROL_RADIUS)
            .border_1()
            .bg(rgb(ui.colors.card))
            .px(SPACE_2)
            .py(SPACE_1)
            .border_color(rgb(if focused {
                ui.colors.ring
            } else {
                ui.colors.input_border
            }))
            .cursor(CursorStyle::IBeam)
            .child(tags)
            .child(
                div()
                    .flex_none()
                    .text_color(rgb(ui.colors.muted_foreground))
                    .child(
                        if open {
                            Icon::ChevronUp
                        } else {
                            Icon::ChevronDown
                        }
                        .draw(14.),
                    ),
            );
        let options = if open {
            self.options(ui, cx)
        } else {
            DropdownContent::new()
        };
        let editor = cx.entity();
        let field = options.suggestions(
            &menu,
            field,
            &self.input,
            move |cx| editor.update(cx, Self::submit_input),
            window,
            cx,
        );
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .child(field)
            .when_some(self.error.clone(), |body, error| {
                body.child(ui.caption(error))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{NativeChange, NodeLabel, NodeList, Selection, Url, choices};

    #[test]
    fn suggestions_filter_names_and_urls_and_preserve_custom_paths() {
        let ap: Url = "https://aps1-1.relay.n0.iroh.link/".parse().unwrap();
        let eu: Url = "https://euc1-1.relay.n0.iroh.link/".parse().unwrap();
        let find = |query: &str| {
            choices(
                NodeList::Relays,
                [ap.clone(), eu.clone(), ap.clone()],
                query,
            )
        };
        assert_eq!(find("").matches.len(), 2);
        assert_eq!(find("PACIFIC").matches, [ap.clone()]);
        assert_eq!(find("euc1").matches, [eu.clone()]);
        assert!(find("pacific").custom.is_none());
        let same = find("https://APS1-1.RELAY.N0.IROH.LINK.");
        assert!(same.custom.is_none());
        assert_eq!(same.matches, [ap.clone()]);
        assert_eq!(
            find("https://custom.example/Nodes").custom.unwrap().path(),
            "/Nodes"
        );
        let turn = NodeList::Turn.parse("turn:example.org").unwrap();
        let same = choices(NodeList::Turn, [turn.clone()], "turn:EXAMPLE.org:3478");
        assert!(same.custom.is_none());
        assert_eq!(same.matches, [turn]);
        assert!(
            choices(NodeList::Turn, [], "https://example.org")
                .custom
                .is_none()
        );
    }

    #[test]
    fn turn_labels_and_filters_distinguish_transports_at_the_same_address() {
        let list = NodeList::Turn;
        let udp = list.parse("turn:example.org:443").unwrap();
        let tcp = list.parse("turn:example.org:443?transport=tcp").unwrap();
        let tls = list.parse("turns:example.org:443").unwrap();
        let available = [udp.clone(), tcp.clone(), tls.clone()];
        let find = |query| choices(list, available.clone(), query).matches;
        assert_eq!(find("example.org:443"), available);
        for (url, protocol) in available.iter().zip(["UDP", "TCP", "TLS"]) {
            let label = NodeLabel::new(url);
            assert_eq!(label.title, "example.org:443");
            assert_eq!(label.transport, Some(protocol));
            assert_eq!(find(protocol), [url.clone()]);
        }
        assert_eq!(find("443 tLs"), [tls.clone()]);
        assert_eq!(find("turns:example.org:443?transport=tcp"), [tls]);
        let ipv6 = NodeLabel::new(&list.parse("turns:[2001:db8::1]").unwrap());
        assert_eq!(ipv6.title, "[2001:db8::1]:5349");
        assert_eq!(ipv6.transport, Some("TLS"));
    }

    #[test]
    fn submitting_a_url_only_adds_it_and_preserves_automatic_selection() {
        let list = NodeList::Relays;
        let official = list.parse("https://relay.example./").unwrap();
        let defaults = [official.clone()];
        let mut s = Selection::default();
        let same = list.parse("https://RELAY.example/").unwrap();
        s.set_url(list, &defaults, &same, true).unwrap();
        assert!(s.desired.is_none() && s.next(list).is_none());
        let custom = list.parse("https://custom.example/Case").unwrap();
        s.set_url(list, &defaults, &custom, true).unwrap();
        assert!(s.next(list).is_some());
        s.finish(true);
        s.set_url(list, &defaults, &custom, true).unwrap();
        assert_eq!(
            s.desired.as_deref(),
            Some([official.clone(), custom.clone()].as_slice())
        );
        assert!(s.next(list).is_none());
        s.set_url(list, &defaults, &same, false).unwrap();
        s.set_url(list, &defaults, &same, true).unwrap();
        assert_eq!(s.desired, Some(vec![custom, official]));
    }

    #[test]
    fn rapid_selections_wait_for_the_previous_write_and_preserve_reset() {
        let mut s = Selection::default();
        let url = NodeList::Sources.parse("https://directory.test/").unwrap();
        let a = Some(vec![url]);
        s.desired = a.clone();
        assert!(matches!(
            s.next(NodeList::Sources),
            Some(NativeChange::NodeUrls { expected: None, .. })
        ));
        s.desired = Some(vec![]);
        assert!(s.next(NodeList::Sources).is_none());
        s.sync(a.as_deref());
        assert_eq!(s.desired, Some(vec![]));
        s.finish(true);
        assert!(
            matches!(s.next(NodeList::Sources), Some(NativeChange::NodeUrls { expected, urls, .. })
            if expected == a && urls == Some(vec![]))
        );
        s.desired = None;
        s.finish(true);
        assert!(
            matches!(s.next(NodeList::Sources), Some(NativeChange::NodeUrls { expected: Some(e), urls: None, .. }) if e.is_empty())
        );
        s.finish(true);
        assert!(s.next(NodeList::Sources).is_none());

        s.desired = Some(vec![]);
        assert!(s.next(NodeList::Sources).is_some());
        s.sync(a.as_deref());
        s.finish(false);
        assert_eq!(s.desired, a);
        assert!(s.next(NodeList::Sources).is_none());
    }
}
