use super::{NetworkOverview, routes};
use paxri_ui::components::{
    Button, ButtonVariant, FilterToolbar, ListScrollHandle, ScrollArea, Select, Ui, input::Input,
};
mod journal;
pub use journal::go_to_latest_button;

use gpui::{prelude::*, *};
use journal::{
    CachedLogRow, CachedName, ESTIMATED_LOG_ROW_HEIGHT, LOG_OVERDRAW,
};
use paxri_core::network_log::{CAPACITY, ConnectionKey, EventKind, Level, NetworkEvent};
use std::{
    borrow::Borrow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    ops::Deref,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkTab {
    #[default]
    Nodes,
    Logs,
}

impl NetworkTab {
    pub const ALL: [Self; 2] = [Self::Nodes, Self::Logs];

    pub fn position(self) -> f32 {
        self as u8 as f32
    }

    fn label(self) -> &'static str {
        match self {
            Self::Nodes => "Nodes",
            Self::Logs => "Logs",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeFilter {
    #[default]
    All,
    Direct,
    Turn,
    Relay,
    Directories,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeUsageFilter {
    #[default]
    All,
    /// Nodes participating in at least one connection (in use, standby, or pending).
    Used,
    /// Nodes currently selected as an active primary route.
    InUse,
}

#[derive(Clone)]
pub enum NetworkAction {
    Tab(NetworkTab),
    Logs(ConnectionKey),
    AllConnections,
    Device(Option<String>),
    MinLevel(Level),
    ClearLogFilters,
    Latest,
    NodeFilter(NodeFilter),
    NodeUsage(NodeUsageFilter),
    NodeDevice(Option<String>),
    ClearNodeFilters,
    Refresh,
}

#[derive(Default)]
pub(super) struct NodeFilters {
    pub kind: NodeFilter,
    pub usage: NodeUsageFilter,
    pub device: Option<String>,
}

struct JournalEntry {
    pub event: NetworkEvent,
    pub time: SharedString,
    pub body: SharedString,
    pub search_base: String,
}

impl JournalEntry {
    fn new(event: NetworkEvent) -> Self {
        let time_str = time(event.time_ms);
        let connection = event
            .connection
            .as_ref()
            .map(|c| format!(" #{}", c.id))
            .unwrap_or_default();
        let body: SharedString =
            format!("{:?}{connection}  {}", event.kind, event.message).into();
        let search_connection = event
            .connection
            .as_ref()
            .map(|c| format!("{} #{}", c.peer, c.id))
            .unwrap_or_default();
        let search_base = format!(
            "{time_str} {:?} {:?} {search_connection} {}",
            event.level, event.kind, event.message
        )
        .to_lowercase();
        Self {
            event,
            time: time_str.into(),
            body,
            search_base,
        }
    }

    pub(super) fn matches_search(&self, query: &str, source_lower: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        query
            .split_whitespace()
            .all(|term| self.search_base.contains(term) || source_lower.contains(term))
    }
}

impl Deref for JournalEntry {
    type Target = NetworkEvent;

    fn deref(&self) -> &Self::Target {
        &self.event
    }
}

struct JournalCache {
    pub last_peers: Vec<(String, String)>,
    pub base_names: BTreeMap<String, String>,
    pub device_names: BTreeMap<String, String>,
    pub sources: BTreeMap<String, CachedName>,
    pub rows: Rc<VecDeque<CachedLogRow>>,
    pub dirty: bool,
    pub names_dirty: bool,
}

pub struct NetworkPage {
    pub tab: NetworkTab,
    motion: Option<(Instant, f32, Duration)>,
    scope: Option<ConnectionKey>,
    device: Option<String>,
    node_filters: NodeFilters,
    node_query: String,
    log_query: String,
    nodes_scroll: ScrollHandle,
    min_level: Level,
    entries: VecDeque<JournalEntry>,
    journal_list: ListScrollHandle,
    journal_cache: RefCell<JournalCache>,
    journal_clearance: Cell<bool>,
}

impl Default for NetworkPage {
    fn default() -> Self {
        Self {
            tab: NetworkTab::default(),
            motion: None,
            scope: None,
            device: None,
            node_filters: NodeFilters::default(),
            node_query: String::new(),
            log_query: String::new(),
            nodes_scroll: ScrollHandle::default(),
            min_level: Level::default(),
            entries: VecDeque::new(),
            journal_list: ListScrollHandle::new(ListAlignment::Top, LOG_OVERDRAW),
            journal_cache: RefCell::new(JournalCache::default()),
            journal_clearance: Cell::new(false),
        }
    }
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
                let value = field.read(cx).text().trim().to_lowercase();
                if logs {
                    if page.log_query != value {
                        page.log_query = value;
                        page.invalidate_log_cache();
                        cx.notify();
                    }
                } else if page.node_query != value {
                    page.node_query = value;
                    page.nodes_scroll.set_offset(Point::default());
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

    pub fn open_connection_logs(&mut self, scope: ConnectionKey) {
        self.tab = NetworkTab::Logs;
        self.finish_motion();
        self.device = Some(scope.peer.clone());
        self.scope = Some(scope);
        self.min_level = Level::Debug;
        self.invalidate_log_cache();
    }

    pub fn open_device_logs(&mut self, peer: String) {
        self.tab = NetworkTab::Logs;
        self.finish_motion();
        self.device = Some(peer);
        self.scope = None;
        self.min_level = Level::Debug;
        self.invalidate_log_cache();
    }

    pub fn recent_route_events(
        &self,
        scope: &ConnectionKey,
        limit: usize,
    ) -> Vec<(SharedString, SharedString)> {
        self.entries
            .iter()
            .rev()
            .filter(|r| r.connection.as_ref() == Some(scope) && r.kind == EventKind::Route)
            .take(limit)
            .map(|event| (event.time.clone(), event.message.clone().into()))
            .collect()
    }

    fn invalidate_log_cache(&mut self) {
        self.journal_cache.get_mut().dirty = true;
        self.journal_list.scroll_to_top();
        self.journal_clearance.set(false);
    }

    pub fn apply(&mut self, action: NetworkAction) {
        match action {
            NetworkAction::Tab(tab) => self.select_tab(tab),
            NetworkAction::Logs(key) => {
                self.device = Some(key.peer.clone());
                self.scope = Some(key);
                self.select_tab(NetworkTab::Logs);
                self.min_level = Level::Debug;
                self.invalidate_log_cache();
            }
            NetworkAction::AllConnections => {
                self.scope = None;
                self.invalidate_log_cache();
            }
            NetworkAction::Device(device) => {
                self.device = device;
                self.scope = None;
                self.invalidate_log_cache();
            }
            NetworkAction::ClearLogFilters => {
                self.scope = None;
                self.device = None;
                self.min_level = Level::Debug;
                self.invalidate_log_cache();
            }
            NetworkAction::MinLevel(level) => {
                self.min_level = level;
                self.invalidate_log_cache();
            }
            NetworkAction::NodeFilter(filter) => {
                self.node_filters.kind = filter;
                self.nodes_scroll.set_offset(Point::default());
            }
            NetworkAction::NodeUsage(usage) => {
                self.node_filters.usage = usage;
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
            NetworkAction::Latest => self.journal_list.scroll_to_top(),
            NetworkAction::Refresh => {}
        }
    }

    fn at_latest(&self) -> bool {
        self.journal_list.at_top()
    }

    /// Returns whether the currently visible Logs tab displays any of the received changes.
    pub fn receive(&mut self, rows: impl IntoIterator<Item = NetworkEvent>, reset: bool) -> bool {
        self.receive_for_peer(rows, reset, None)
    }

    /// Returns whether the Logs tab or the viewed `active_peer` detail view needs a redraw.
    pub fn receive_for_peer(
        &mut self,
        rows: impl IntoIterator<Item = NetworkEvent>,
        reset: bool,
        active_peer: Option<&str>,
    ) -> bool {
        if reset {
            self.entries.clear();
            let cache = self.journal_cache.get_mut();
            Rc::make_mut(&mut cache.rows).clear();
            cache.dirty = true;
            cache.names_dirty = true;
            self.journal_list
                .reset_with_uniform_height(0, ESTIMATED_LOG_ROW_HEIGHT);
            self.journal_clearance.set(false);
        }
        let mut max_evicted_seq = None;
        let mut evicted_had_peer = false;
        let mut added_count = 0;
        let mut matched_peer_route = false;
        for row in rows {
            if self.entries.back().is_some_and(|last| last.seq >= row.seq) {
                continue;
            }
            if self.entries.len() == CAPACITY
                && let Some(evicted) = self.entries.pop_front()
            {
                max_evicted_seq = Some(evicted.seq);
                if evicted.connection.is_some() {
                    evicted_had_peer = true;
                }
                if evicted.kind == EventKind::Route
                    && active_peer.is_some()
                    && active_peer == evicted.connection.as_ref().map(|k| k.peer.as_str())
                {
                    matched_peer_route = true;
                }
            }
            if row.kind == EventKind::Route
                && active_peer.is_some()
                && active_peer == row.connection.as_ref().map(|k| k.peer.as_str())
            {
                matched_peer_route = true;
            }
            self.entries.push_back(JournalEntry::new(row));
            added_count += 1;
        }
        if added_count == 0 && !reset {
            return false;
        }
        let pinned = self.at_latest();
        let cache = self.journal_cache.get_mut();
        if reset || cache.dirty {
            cache.names_dirty = true;
        } else {
            let mut removed_tail = 0;
            if let Some(max_seq) = max_evicted_seq {
                if evicted_had_peer {
                    cache.names_dirty = true;
                }
                let cached_rows = Rc::make_mut(&mut cache.rows);
                while cached_rows.back().is_some_and(|row| row.seq <= max_seq) {
                    cached_rows.pop_back();
                    removed_tail += 1;
                }
                if removed_tail > 0 {
                    let old_len = self.journal_list.item_count();
                    self.journal_list
                        .splice(old_len.saturating_sub(removed_tail)..old_len, 0);
                }
            }
            let mut added_visible = 0;
            let start = self.entries.len().saturating_sub(added_count);
            for entry in self.entries.range(start..) {
                let peer = entry.event.connection.as_ref().map(|k| k.peer.as_str());
                if let Some(peer) = peer {
                    cache.ensure_peer_fallback(peer);
                }
                if !matches_event_filters(
                    &self.scope,
                    &self.device,
                    self.min_level,
                    &entry.event,
                ) {
                    continue;
                }
                let (display, lower) = cache.source_for(peer);
                if entry.matches_search(&self.log_query, lower) {
                    Rc::make_mut(&mut cache.rows).push_front(CachedLogRow::from_entry(entry, display));
                    added_visible += 1;
                }
            }
            if added_visible > 0 {
                self.journal_list.splice(0..0, added_visible);
                if pinned {
                    self.journal_list.scroll_to_top();
                }
            }
            if removed_tail > 0 {
                let new_len = self.journal_list.item_count();
                if new_len > 0 {
                    self.journal_list.remeasure_items(new_len - 1..new_len);
                }
            }
        }
        reset || self.tab == NetworkTab::Logs || self.motion.is_some() || matched_peer_route
    }

    fn matches_event(&self, event: &NetworkEvent) -> bool {
        matches_event_filters(&self.scope, &self.device, self.min_level, event)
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
                .global::<paxri_ui::theme::fonts::MonospaceFonts>()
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
        let usage_action = controls.action.clone();
        let usage = Select::new("network-node-usage", self.node_filters.usage,
            move |usage: &NodeUsageFilter, w, cx| usage_action(NetworkAction::NodeUsage(*usage), w, cx))
            .option(NodeUsageFilter::All, "All nodes")
            .option(NodeUsageFilter::Used, "In use & standby")
            .option(NodeUsageFilter::InUse, "In use only");
        let refresh = data.directory.filter(|d| !d.sources.is_empty()).map(|d| {
            controls.button("network-refresh", "Refresh directories", ButtonVariant::Ghost, NetworkAction::Refresh)
                .disabled(d.sources.iter().any(|s| s.fetching))
        });
        let nodes = routes::collect(data, self.node_filters.device.as_deref());
        let devices = controls.device_filter("network-node-device", &self.node_filters.device,
            &nodes.devices, NetworkAction::NodeDevice);
        let (list, shown, total) = data.inventory(
            controls.ui,
            &controls.mono,
            controls.compact,
            refresh,
            nodes,
            &self.node_filters,
            &self.node_query,
        );
        let clear = controls.action.clone();
        let toolbar = FilterToolbar::new("network-node-filters", "Node filters", search,
            usize::from(self.node_filters.kind != NodeFilter::All)
                + usize::from(self.node_filters.usage != NodeUsageFilter::All)
                + usize::from(self.node_filters.device.is_some()))
            .group("Type", filter)
            .group("Usage", usage)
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
                .px(paxri_ui::theme::SPACE_3)
                .h(paxri_ui::theme::BUTTON_HEIGHT)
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
                    let inset = paxri_ui::theme::SPACE_3;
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
                                fill(bounds, rgb(colors.primary.background))
                                    .corner_radii(track.size.height / 2.),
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
    fn device_filter<K: Borrow<str> + Ord>(
        &self,
        id: &'static str,
        selected: &Option<String>,
        names: &BTreeMap<K, String>,
        change: fn(Option<String>) -> NetworkAction,
    ) -> Select<Option<String>> {
        let action = self.action.clone();
        let mut devices = Select::new(id, Some(selected.clone()), move |value: &Option<String>, w, cx| {
            action(change(value.clone()), w, cx)
        }).option(None, "All devices");
        let mut options: Vec<_> = names.iter().collect();
        options.sort_by_key(|(_, name)| *name);
        for (id, name) in options {
            devices = devices.option(Some(id.borrow().to_owned()), name.clone());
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
    ) -> Button {
        let action = self.action.clone();
        self.ui
            .button(variant, id.into(), label)
            .on_click(move |_, w, cx| action(event.clone(), w, cx))
    }
}

fn matches_event_filters(
    scope: &Option<ConnectionKey>,
    device: &Option<String>,
    min_level: Level,
    event: &NetworkEvent,
) -> bool {
    scope
        .as_ref()
        .is_none_or(|key| Some(key) == event.connection.as_ref())
        && device
            .as_ref()
            .is_none_or(|peer| event.connection.as_ref().is_some_and(|k| &k.peer == peer))
        && event.level >= min_level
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
    fn opening_device_or_connection_logs_switches_to_logs_and_sets_scope() {
        let mut page = NetworkPage::default();
        let first = event(1, 7, 0, EventKind::Route);
        let scope = first.connection.clone().unwrap();
        page.open_connection_logs(scope.clone());
        assert_eq!(page.tab, NetworkTab::Logs);
        assert!(page.matches_event(&first));
        let mut same_peer_other_link = event(2, 8, 0, EventKind::Connection);
        same_peer_other_link.connection.as_mut().unwrap().peer = "peer".into();
        assert!(!page.matches_event(&same_peer_other_link));

        page.apply(NetworkAction::MinLevel(Level::Warn));
        page.open_device_logs("other".into());
        assert_eq!(page.tab, NetworkTab::Logs);
        assert!(!page.matches_event(&first));
        let mut other = event(3, 9, 0, EventKind::Connection);
        other.connection.as_mut().unwrap().peer = "other".into();
        assert!(page.matches_event(&other));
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
        page.apply(NetworkAction::ClearLogFilters);
        assert_eq!(ids(&page), [2]);
        page.log_query = "local directory".into();
        assert_eq!(ids(&page), [3]);
    }

    #[test]
    fn overlapping_snapshots_and_gateway_restart() {
        let mut page = NetworkPage::default();
        let sample = |n| event(n, 1, 0, EventKind::Route);
        page.receive((1..=CAPACITY as u64).map(sample), false);
        page.receive((2..=CAPACITY as u64 + 1).map(sample), false);
        assert_eq!(page.entries.len(), CAPACITY);
        assert_eq!(page.entries.front().unwrap().seq, 2);
        page.receive([sample(1)], true);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].seq, 1);
    }

    #[test]
    fn incremental_log_updates_anchor_scrolled_position_and_pin_at_latest() {
        use super::super::NetworkPeer;
        use gpui::{ListOffset, px};

        let peers = [NetworkPeer {
            platform: paxri_config::DevicePlatform::Unknown,
            name: "Laptop",
            key: "peer",
            connections: &[],
        }];
        let mut page = NetworkPage::default();
        page.tab = NetworkTab::Logs;
        page.receive((1..=10).map(|n| event(n, 1, 0, EventKind::Route)), false);
        page.sync_journal(&peers);
        assert_eq!(page.journal_list.item_count(), 10);
        assert!(page.at_latest());
        assert_eq!(page.journal_cache.borrow().rows[3].seq, 7);

        // Scroll away from latest; new arrivals should shift the anchor index to keep seq 7 in place.
        page.journal_list.list_state().scroll_to(ListOffset {
            item_ix: 3,
            offset_in_item: px(12.),
        });
        assert!(!page.at_latest());
        page.receive([event(11, 1, 0, EventKind::Route), event(12, 1, 0, EventKind::Route)], false);
        let top = page.journal_list.logical_scroll_top();
        assert_eq!(top.item_ix, 5);
        assert_eq!(top.offset_in_item, px(12.));
        assert_eq!(page.journal_cache.borrow().rows[top.item_ix].seq, 7);
        assert_eq!(page.journal_list.item_count(), 12);

        // Jumping to latest keeps index 0 pinned even after subsequent arrivals.
        page.apply(NetworkAction::Latest);
        assert!(page.at_latest());
        page.receive([event(13, 1, 0, EventKind::Route), event(14, 1, 0, EventKind::Route)], false);
        assert!(page.at_latest());
        assert_eq!(page.journal_list.logical_scroll_top().item_ix, 0);
        assert_eq!(page.journal_cache.borrow().rows[0].seq, 14);

        // Ring buffer eviction removes matching rows from the tail cleanly.
        let end = CAPACITY as u64 + 15;
        page.receive((15..=end).map(|n| event(n, 1, 0, EventKind::Route)), false);
        assert_eq!(page.journal_list.item_count(), CAPACITY);
        assert_eq!(page.journal_cache.borrow().rows.len(), CAPACITY);
        assert_eq!(page.journal_cache.borrow().rows.front().unwrap().seq, end);
        assert_eq!(page.journal_cache.borrow().rows.back().unwrap().seq, end - CAPACITY as u64 + 1);
    }

    #[test]
    fn peer_rename_refreshes_cached_sources_and_search_results() {
        use super::super::NetworkPeer;
        use gpui::{ListOffset, px};

        let mut page = NetworkPage::default();
        page.tab = NetworkTab::Logs;
        page.receive((1..=5).map(|n| event(n, 1, 0, EventKind::Route)), false);
        let phone = [NetworkPeer {
            platform: paxri_config::DevicePlatform::Unknown,
            name: "Phone",
            key: "peer",
            connections: &[],
        }];
        page.sync_journal(&phone);
        assert_eq!(page.journal_cache.borrow().rows[0].source.as_ref(), "Phone");

        // Renaming without a search query updates labels in place and preserves scroll position.
        page.journal_list.list_state().scroll_to(ListOffset {
            item_ix: 2,
            offset_in_item: px(4.),
        });
        let pixel = [NetworkPeer {
            platform: paxri_config::DevicePlatform::Unknown,
            name: "Pixel",
            key: "peer",
            connections: &[],
        }];
        page.sync_journal(&pixel);
        assert_eq!(page.journal_cache.borrow().rows[0].source.as_ref(), "Pixel");
        assert_eq!(page.journal_list.logical_scroll_top().item_ix, 2);

        // With a search query active, renaming updates match results.
        page.log_query = "pixel".into();
        page.invalidate_log_cache();
        page.sync_journal(&pixel);
        assert_eq!(page.journal_list.item_count(), 5);
        let laptop = [NetworkPeer {
            platform: paxri_config::DevicePlatform::Unknown,
            name: "Laptop",
            key: "peer",
            connections: &[],
        }];
        page.sync_journal(&laptop);
        assert_eq!(page.journal_list.item_count(), 0);
    }

    #[test]
    fn receive_only_requests_redraw_when_logs_or_active_peer_route_changes() {
        let mut page = NetworkPage::default();
        page.tab = NetworkTab::Nodes;
        assert!(!page.receive([event(1, 1, 0, EventKind::Route)], false));

        assert!(!page.receive_for_peer([event(2, 1, 0, EventKind::Turn)], false, Some("peer")));
        let mut other = event(3, 2, 0, EventKind::Route);
        other.connection.as_mut().unwrap().peer = "other".into();
        assert!(!page.receive_for_peer([other], false, Some("peer")));
        assert!(page.receive_for_peer([event(4, 1, 0, EventKind::Route)], false, Some("peer")));

        page.tab = NetworkTab::Logs;
        assert!(!page.receive([event(4, 1, 0, EventKind::Route)], false));
        assert!(page.receive([event(5, 1, 0, EventKind::Turn)], false));
    }

    #[test]
    fn clearing_node_filters_resets_type_usage_and_device() {
        use super::{NodeFilter, NodeUsageFilter};

        let mut page = NetworkPage::default();
        page.apply(NetworkAction::NodeFilter(NodeFilter::Turn));
        page.apply(NetworkAction::NodeUsage(NodeUsageFilter::InUse));
        page.apply(NetworkAction::NodeDevice(Some("peer".into())));
        assert_eq!(page.node_filters.usage, NodeUsageFilter::InUse);
        assert_eq!(page.node_filters.device.as_deref(), Some("peer"));

        page.apply(NetworkAction::ClearNodeFilters);
        assert_eq!(page.node_filters.kind, NodeFilter::All);
        assert_eq!(page.node_filters.usage, NodeUsageFilter::All);
        assert_eq!(page.node_filters.device, None);
    }
}
