use super::{NetworkOverview, routes};
use crate::components::{ButtonVariant, FilterToolbar, ScrollArea, Select, Ui, input::Input};
mod connections;
mod journal;

use gpui::{prelude::*, *};
use paxri_core::network_log::{CAPACITY, ConnectionKey, Level, NetworkEvent};
use std::{cell::{Cell, RefCell}, collections::{BTreeMap, VecDeque}, rc::Rc, time::{Duration, Instant}};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkTab {
    #[default]
    Connections,
    Nodes,
    Logs,
}

impl NetworkTab {
    pub const ALL: [Self; 3] = [Self::Connections, Self::Nodes, Self::Logs];

    pub fn position(self) -> f32 {
        self as u8 as f32
    }

    fn label(self) -> &'static str {
        match self {
            Self::Connections => "Connections",
            Self::Nodes => "Nodes",
            Self::Logs => "Logs",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum NodeFilter {
    #[default]
    All,
    Direct,
    Turn,
    Relay,
    Directories,
}

#[derive(Clone)]
pub enum NetworkAction {
    Tab(NetworkTab),
    Logs(ConnectionKey),
    AllConnections,
    Device(Option<String>),
    MinLevel(Level),
    Raw(bool),
    ClearLogFilters,
    Latest,
    NodeFilter(NodeFilter),
    NodeDevice(Option<String>),
    ClearNodeFilters,
    Refresh,
    Expand { peer: String, link: String },
    Collapse,
}

#[derive(Default)]
pub(super) struct NodeFilters {
    pub kind: NodeFilter,
    pub device: Option<String>,
}

struct ExpandedConnection {
    peer: String,
    // A link from device details selects the first connection as soon as a snapshot arrives.
    link: Option<String>,
}

#[derive(Default)]
pub struct NetworkPage {
    connections_scroll: ScrollHandle,
    reveal_peer: Cell<bool>,
    pub tab: NetworkTab,
    motion: Option<(Instant, f32, Duration)>,
    scope: Option<ConnectionKey>,
    device: Option<String>,
    expanded: Option<ExpandedConnection>,
    node_filters: NodeFilters,
    node_query: String,
    log_query: String,
    nodes_scroll: ScrollHandle,
    min_level: Level,
    raw: bool,
    entries: VecDeque<NetworkEvent>,
    journal_scroll: ScrollHandle,
    journal_rows: RefCell<Vec<u64>>,
}

pub struct NetworkSearch {
    pub nodes: Entity<Input>,
    pub logs: Entity<Input>,
}

impl NetworkSearch {
    pub fn new<T: 'static>(page: fn(&mut T) -> &mut NetworkPage, cx: &mut Context<T>) -> Self {
        let mut search = |label, logs| {
            let input = Input::search(label, cx);
            cx.observe(&input, move |owner, field, cx| {
                let page = page(owner);
                let (query, scroll) = if logs {
                    (&mut page.log_query, &page.journal_scroll)
                } else {
                    (&mut page.node_query, &page.nodes_scroll)
                };
                let value = field.read(cx).text().trim().to_lowercase();
                if *query != value {
                    *query = value;
                    scroll.set_offset(Point::default());
                    cx.notify();
                }
            }).detach();
            input
        };
        Self { nodes: search("Search nodes…", false), logs: search("Search logs…", true) }
    }

    pub fn active(&self, tab: NetworkTab) -> Option<&Entity<Input>> {
        match tab {
            NetworkTab::Nodes => Some(&self.nodes),
            NetworkTab::Logs => Some(&self.logs),
            NetworkTab::Connections => None,
        }
    }
}

impl NetworkPage {
    pub fn position(&self, reduced: bool) -> f32 {
        let target = self.tab.position();
        let Some((start, from, duration)) = self.motion else { return target };
        if reduced { return target; }
        let remaining = (1. - start.elapsed().div_duration_f32(duration)).clamp(0., 1.);
        target + (from - target) * remaining.powi(3)
    }

    pub fn render_position(&self, window: &Window, cx: &App) -> f32 {
        let position = self.position(cx.reduce_motion());
        if position != self.tab.position() { window.request_animation_frame(); }
        position
    }

    pub fn finish_motion(&mut self) {
        self.motion = None;
    }

    pub fn settle(&mut self, tab: NetworkTab, from: f32, duration: Duration) {
        self.tab = tab;
        self.motion = ((from - tab.position()).abs() > 1e-4 && !duration.is_zero())
            .then(|| (Instant::now(), from, duration));
    }

    fn select_tab(&mut self, tab: NetworkTab) {
        if self.tab != tab {
            self.settle(tab, self.position(false), Duration::from_millis(240));
        }
    }

    pub fn open_peer(&mut self, peer: String) {
        self.tab = NetworkTab::Connections;
        self.finish_motion();
        self.expanded = Some(ExpandedConnection {
            peer: peer.clone(),
            link: None,
        });
        self.reveal_peer.set(true);
        self.apply(NetworkAction::Device(Some(peer)));
        self.min_level = Level::Debug;
    }

    fn expanded_peer(&self) -> Option<&str> {
        self.expanded
            .as_ref()
            .filter(|_| self.tab == NetworkTab::Connections)
            .map(|e| e.peer.as_str())
    }

    pub fn apply(&mut self, action: NetworkAction) {
        match action {
            NetworkAction::Tab(tab) => self.select_tab(tab),
            NetworkAction::Logs(key) => {
                self.device = Some(key.peer.clone());
                self.scope = Some(key);
                self.select_tab(NetworkTab::Logs);
                self.min_level = Level::Debug;
                self.journal_scroll.set_offset(Point::default());
            }
            NetworkAction::AllConnections => {
                self.scope = None;
                self.journal_scroll.set_offset(Point::default());
            }
            NetworkAction::Device(device) => {
                self.device = device;
                self.scope = None;
                self.journal_scroll.set_offset(Point::default());
            }
            NetworkAction::ClearLogFilters => {
                self.scope = None;
                self.device = None;
                self.min_level = Level::Debug;
                self.journal_scroll.set_offset(Point::default());
            }
            NetworkAction::Raw(raw) => self.raw = raw,
            NetworkAction::MinLevel(level) => {
                self.min_level = level;
                self.journal_scroll.set_offset(Point::default());
            }
            NetworkAction::NodeFilter(filter) => {
                self.node_filters.kind = filter;
                self.nodes_scroll.set_offset(Point::default());
            }
            NetworkAction::NodeDevice(device) => {
                self.node_filters.device = device;
                self.nodes_scroll.set_offset(Point::default());
            }
            NetworkAction::ClearNodeFilters => {
                self.node_filters = NodeFilters::default();
                self.nodes_scroll.set_offset(Point::default());
            }
            NetworkAction::Expand { peer, link } => {
                self.expanded = Some(ExpandedConnection {
                    peer,
                    link: Some(link),
                });
                self.reveal_peer.set(false);
            }
            NetworkAction::Collapse => {
                self.expanded = None;
                self.reveal_peer.set(false);
            }
            NetworkAction::Latest => self.journal_scroll.set_offset(Point::default()),
            NetworkAction::Refresh => {}
        }
    }

    fn at_latest(&self) -> bool {
        self.journal_scroll.offset().y >= px(-2.)
    }

    pub fn receive(&mut self, rows: impl IntoIterator<Item = NetworkEvent>, reset: bool) {
        if reset {
            self.entries.clear();
            self.journal_rows.get_mut().clear();
            self.journal_scroll.set_offset(Point::default());
        }
        for row in rows {
            if self.entries.back().is_some_and(|last| last.seq >= row.seq) {
                continue;
            }
            if self.entries.len() == CAPACITY {
                self.entries.pop_front();
            }
            self.entries.push_back(row);
        }
    }

    fn matches_event(&self, event: &NetworkEvent) -> bool {
        self.scope
            .as_ref()
            .is_none_or(|key| Some(key) == event.connection.as_ref())
            && self
                .device
                .as_ref()
                .is_none_or(|peer| event.connection.as_ref().is_some_and(|k| &k.peer == peer))
            && event.level >= self.min_level
    }

    pub fn render(
        &self,
        data: NetworkOverview<'_>,
        log_notice: Option<&str>,
        progress: f32,
        search: &NetworkSearch,
        width: Pixels,
        ui: Ui,
        cx: &App,
        action: impl Fn(NetworkAction, &mut Window, &mut App) + 'static,
    ) -> Div {
        let log_search = search.logs.clone();
        let controls = Controls {
            ui,
            mono: cx
                .global::<crate::theme::fonts::MonospaceFonts>()
                .default
                .font
                .clone(),
            action: Rc::new(move |event, w, cx| {
                if matches!(event, NetworkAction::Logs(_)) {
                    log_search.update(cx, |field, cx| field.set_text("", cx));
                }
                action(event, w, cx);
            }),
            compact: width <= px(480.),
        };
        let progress = progress.clamp(0., NetworkTab::Logs.position());
        let header = div()
            .flex_none()
            .px_3()
            .child(self.tab_strip(progress, &controls));
        let mut pages = div().relative().flex_1().min_h_0().overflow_hidden();
        let sheet = |x: f32| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .w_full()
                .left(relative(x))
                .overflow_hidden()
                .flex()
                .flex_col()
                .bg(rgb(ui.colors.canvas.background))
        };
        for tab in NetworkTab::ALL {
            let offset = tab.position() - progress;
            if offset.abs() >= 1. { continue; }
            let content = match tab {
                NetworkTab::Connections => ScrollArea::new(
                    "network-status-connections", self.connections(&data, log_notice, &controls),
                ).with_handle(self.connections_scroll.clone()).into_any_element(),
                NetworkTab::Nodes => self.nodes(&data, &search.nodes, &controls).into_any_element(),
                NetworkTab::Logs => self.log_view(
                    data.peers.as_deref().unwrap_or_default(), log_notice, &search.logs, &controls,
                ).into_any_element(),
            };
            pages = pages.child(sheet(offset).child(content));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(ui.separator())
            .child(pages)
    }
    fn nodes(&self, data: &NetworkOverview<'_>, search: &Entity<Input>, controls: &Controls) -> Div {
        let action = controls.action.clone();
        let filter = Select::new("network-node-filter", self.node_filters.kind,
            move |kind: &NodeFilter, w, cx| action(NetworkAction::NodeFilter(*kind), w, cx))
            .option(NodeFilter::All, "All types")
            .option(NodeFilter::Direct, "Direct")
            .option(NodeFilter::Turn, "TURN")
            .option(NodeFilter::Relay, "iroh Relay")
            .option(NodeFilter::Directories, "Directories");
        let refresh = data.directory.filter(|d| !d.sources.is_empty()).map(|d| {
            controls.button("network-refresh", "Refresh directories", ButtonVariant::Ghost, NetworkAction::Refresh)
                .disabled(d.sources.iter().any(|s| s.fetching))
        });
        let nodes = routes::collect(data, self.node_filters.device.as_deref());
        let devices = controls.device_filter("network-node-device", &self.node_filters.device,
            &nodes.devices, NetworkAction::NodeDevice);
        let (list, shown, total) = data.inventory(controls.ui, refresh, nodes, &self.node_filters, &self.node_query);
        let clear = controls.action.clone();
        let toolbar = FilterToolbar::new("network-node-filters", "Node filters", search,
            usize::from(self.node_filters.kind != NodeFilter::All) + usize::from(self.node_filters.device.is_some()))
            .group("Type", filter)
            .group("Device", devices)
            .clear(move |w, cx| clear(NetworkAction::ClearNodeFilters, w, cx))
            .results(shown, total);
        div().size_full().flex().flex_col()
            .child(div().px(controls.inset()).py_2().child(toolbar))
            .child(ScrollArea::new("network-status-nodes", div().px(controls.inset()).pb_4().child(list))
                .with_handle(self.nodes_scroll.clone()))
    }

    fn tab_strip(&self, progress: f32, controls: &Controls) -> Stateful<Div> {
        let colors = controls.ui.colors;
        let tab = |view: NetworkTab| {
            let title = view.label();
            let emphasis = (1. - (progress - view.position()).abs()).max(0.);
            let action = controls.action.clone();
            let foreground = rgb(colors.canvas.foreground);
            div()
                .id(("network-tab", view as usize))
                .role(Role::Tab)
                .aria_label(title)
                .aria_selected(self.tab == view)
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .flex_none()
                .px(crate::theme::SPACE_3)
                .h(crate::theme::BUTTON_HEIGHT)
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .border_color(transparent_black())
                .text_color(rgb(colors.muted_foreground).blend(foreground.opacity(emphasis)))
                .hover(move |tab| tab.text_color(foreground))
                .focus_visible(move |tab| tab.border_color(rgb(colors.ring)))
                .on_click(move |_, w, cx| action(NetworkAction::Tab(view), w, cx))
                .child(title)
        };
        let underline = Rc::new(Cell::new(None));
        let measured = underline.clone();
        div()
            .on_children_prepainted(move |tabs, _, _| {
                let index = (progress.floor() as usize).min(NetworkTab::ALL.len() - 2);
                let fraction = progress - index as f32;
                if let Some([first, second]) = tabs.get(index..index + 2) {
                    let inset = crate::theme::SPACE_3;
                    let left = first.left() + (second.left() - first.left()) * fraction + inset;
                    let right = first.right() + (second.right() - first.right()) * fraction - inset;
                    measured.set(Some((left, right)));
                }
            })
            .id("network-tab-strip")
            .role(Role::TabList)
            .aria_label("Network status views")
            .relative()
            .w_full()
            .flex()
            .children(NetworkTab::ALL.into_iter().map(tab))
            .child(
                canvas(
                    |_, _, _| (),
                    move |track, _, window, _| {
                        if let Some((left, right)) = underline.get() {
                            let bounds = Bounds::new(
                                point(left, track.top()),
                                size(right - left, track.size.height),
                            );
                            window.paint_quad(
                                fill(bounds, rgb(colors.primary.background)).corner_radii(px(1.)),
                            );
                        }
                    },
                )
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .h(px(2.)),
            )
    }
}

type ActionHandler = Rc<dyn Fn(NetworkAction, &mut Window, &mut App)>;

struct Controls {
    ui: Ui,
    mono: Font,
    action: ActionHandler,
    compact: bool,
}

impl Controls {
    fn device_filter(&self, id: &'static str, selected: &Option<String>, names: &BTreeMap<&str, String>,
        change: fn(Option<String>) -> NetworkAction) -> Select<Option<String>> {
        let action = self.action.clone();
        let mut devices = Select::new(id, Some(selected.clone()), move |value: &Option<String>, w, cx| {
            action(change(value.clone()), w, cx)
        }).option(None, "All devices");
        let mut options: Vec<_> = names.iter().collect();
        options.sort_by_key(|(_, name)| *name);
        for (&id, name) in options {
            devices = devices.option(Some(id.to_owned()), name.clone());
        }
        if let Some(id) = selected && !names.contains_key(id.as_str()) {
            devices = devices.option(Some(id.clone()), id.chars().take(12).collect::<String>());
        }
        devices
    }

    fn inset(&self) -> Pixels {
        px(if self.compact { 14. } else { 22. })
    }

    fn button(
        &self,
        id: impl Into<SharedString>,
        label: &'static str,
        variant: ButtonVariant,
        event: NetworkAction,
    ) -> crate::components::Button {
        let action = self.action.clone();
        self.ui
            .button(variant, id.into(), label)
            .on_click(move |_, w, cx| action(event.clone(), w, cx))
    }
}

fn time(ms: i64) -> String {
    let sec = ms.div_euclid(1000).rem_euclid(86400);
    format!("{:02}:{:02}:{:02} UTC", sec / 3600, sec / 60 % 60, sec % 60)
}

#[cfg(test)]
mod tests {
    use super::{NetworkAction, NetworkPage, NetworkTab};
    use paxri_core::network_log::{CAPACITY, ConnectionKey, EventKind, Level, NetworkEvent};

    fn event(seq: u64, id: u64, opened_ms: i64, kind: EventKind) -> NetworkEvent {
        NetworkEvent {
            seq,
            time_ms: 20,
            connection: Some(ConnectionKey {
                peer: "peer".into(),
                id,
                opened_ms,
            }),
            kind,
            level: Level::Info,
            message: String::new(),
        }
    }

    #[test]
    fn a_scoped_view_excludes_other_links_and_later_reuse_of_the_same_id() {
        let mut page = NetworkPage::default();
        let initial = event(1, 11, 2, EventKind::Route);
        page.apply(NetworkAction::Logs(initial.connection.clone().unwrap()));
        page.receive(
            [
                initial.clone(),
                event(2, 12, 2, EventKind::Route),
                event(3, 11, 5, EventKind::Route),
                event(4, 11, 2, EventKind::Connection),
            ],
            false,
        );
        let selected: Vec<_> = page
            .entries
            .iter()
            .filter(|e| page.matches_event(e))
            .map(|e| e.seq)
            .collect();
        assert_eq!(selected, [1, 4]);
        page.apply(NetworkAction::AllConnections);
        assert_eq!(
            page.entries
                .iter()
                .filter(|e| page.matches_event(e))
                .count(),
            4
        );
    }

    #[test]
    fn opening_a_device_selects_its_connections_and_clears_the_previous_log_scope() {
        let mut page = NetworkPage::default();
        let previous = event(1, 7, 0, EventKind::Route);
        page.apply(NetworkAction::Logs(previous.connection.clone().unwrap()));
        page.apply(NetworkAction::MinLevel(Level::Warn));

        page.open_peer("other".into());
        assert_eq!(page.expanded_peer(), Some("other"));
        assert!(page.reveal_peer.get());
        assert!(!page.matches_event(&previous));
        let mut next = event(2, 8, 0, EventKind::Connection);
        next.connection.as_mut().unwrap().peer = "other".into();
        assert!(page.matches_event(&next));
        page.apply(NetworkAction::Tab(NetworkTab::Logs));
        assert_eq!(page.expanded_peer(), None);
        page.apply(NetworkAction::Tab(NetworkTab::Connections));
        assert_eq!(page.expanded_peer(), Some("other"));
    }

    #[test]
    fn log_search_combines_with_filters_in_newest_first_order() {
        use std::collections::BTreeMap;
        let names = BTreeMap::from([("peer", "Z Flip3".to_owned())]);
        let mut page = NetworkPage::default();
        let mut warning = event(2, 12, 0, EventKind::Turn);
        warning.level = Level::Warn;
        warning.message = "Validation failed".into();
        let mut local = event(3, 0, 0, EventKind::Directory);
        local.connection = None;
        let mut debug = event(1, 7, 0, EventKind::Route);
        debug.level = Level::Debug;
        page.receive([debug, warning, local], false);
        let ids = |page: &NetworkPage| page.visible_events(&names).map(|(row, _)| row.seq).collect::<Vec<_>>();
        assert_eq!(ids(&page), [3, 2, 1]);
        page.apply(NetworkAction::MinLevel(Level::Info));
        assert_eq!(ids(&page), [3, 2]);
        page.apply(NetworkAction::MinLevel(Level::Warn));
        assert_eq!(ids(&page), [2]);
        page.log_query = "flip3   failed #12 turn".into();
        page.apply(NetworkAction::Device(Some("peer".into())));
        page.apply(NetworkAction::MinLevel(Level::Warn));
        assert_eq!(ids(&page), [2]);
        page.apply(NetworkAction::Device(Some("other".into())));
        assert!(ids(&page).is_empty());
        page.apply(NetworkAction::Raw(true));
        page.apply(NetworkAction::ClearLogFilters);
        assert_eq!(ids(&page), [2]);
        assert!(page.raw);
        page.log_query = "local directory".into();
        assert_eq!(ids(&page), [3]);
    }

    #[test]
    fn overlapping_snapshots_and_gateway_restart() {
        let mut page = NetworkPage::default();
        let sample = |n| event(n, 1, 0, EventKind::Route);
        page.receive((1..=192).map(sample), false);
        page.receive((2..=193).map(sample), false);
        assert_eq!(page.entries.len(), CAPACITY);
        assert_eq!(page.entries.front().unwrap().seq, 2);
        page.receive([sample(1)], true);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].seq, 1);
    }
}
