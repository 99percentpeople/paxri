use super::{Controls, JournalCache, JournalEntry, NetworkAction, NetworkPage, NetworkTab, time};
use crate::{
    components::{
        Button, ButtonVariant, FLOATING_ACTION_CLEARANCE, FilterToolbar, Icon, ListScrollArea,
        Select, Ui, input::Input,
    },
    network::{NetworkPeer, routes},
    theme::{TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
use paxri_core::network_log::Level;
#[cfg(test)]
use paxri_core::network_log::NetworkEvent;
use std::{
    collections::{BTreeMap, VecDeque},
    rc::Rc,
};

pub(super) const LOG_OVERDRAW: Pixels = px(240.);
pub(super) const ESTIMATED_LOG_ROW_HEIGHT: Pixels = px(50.);

#[derive(Clone)]
pub(super) struct CachedLogRow {
    pub seq: u64,
    pub peer: Option<String>,
    pub time: SharedString,
    pub level: Level,
    pub source: SharedString,
    pub body: SharedString,
}

impl CachedLogRow {
    pub(super) fn from_entry(entry: &JournalEntry, source: SharedString) -> Self {
        Self {
            seq: entry.event.seq,
            peer: entry.event.connection.as_ref().map(|c| c.peer.clone()),
            time: entry.time.clone(),
            level: entry.event.level,
            source,
            body: entry.body.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct CachedName {
    pub display: SharedString,
    pub lower: String,
}

impl CachedName {
    fn new(name: &str) -> Self {
        Self {
            display: name.to_owned().into(),
            lower: name.to_lowercase(),
        }
    }
}

impl Default for JournalCache {
    fn default() -> Self {
        Self {
            last_peers: Vec::new(),
            base_names: BTreeMap::new(),
            device_names: BTreeMap::new(),
            sources: BTreeMap::new(),
            rows: Rc::new(VecDeque::new()),
            dirty: true,
            names_dirty: true,
        }
    }
}

impl JournalCache {
    pub(super) fn peer_fallback(id: &str) -> String {
        id.chars().take(12).collect()
    }

    pub(super) fn ensure_peer_fallback(&mut self, peer: &str) {
        if !self.device_names.contains_key(peer) {
            let fallback = Self::peer_fallback(peer);
            self.sources
                .insert(peer.to_owned(), CachedName::new(&fallback));
            self.device_names.insert(peer.to_owned(), fallback);
        }
    }

    pub(super) fn source_for(&self, peer: Option<&str>) -> (SharedString, &str) {
        match peer.and_then(|id| self.sources.get(id)) {
            Some(name) => (name.display.clone(), name.lower.as_str()),
            None => (SharedString::new_static("Local"), "local"),
        }
    }

    fn rebuild_names(&mut self, entries: &VecDeque<JournalEntry>) -> bool {
        let mut device_names = self.base_names.clone();
        for id in entries
            .iter()
            .filter_map(|e| e.event.connection.as_ref().map(|c| c.peer.as_str()))
        {
            if !device_names.contains_key(id) {
                device_names.insert(id.to_owned(), Self::peer_fallback(id));
            }
        }
        let sources: BTreeMap<String, CachedName> = device_names
            .iter()
            .map(|(id, name)| (id.clone(), CachedName::new(name)))
            .collect();
        let changed = sources != self.sources;
        self.device_names = device_names;
        self.sources = sources;
        self.names_dirty = false;
        changed
    }
}

impl Ui {
    pub fn go_to_latest_button(self) -> Button {
        let label = "Go to latest";
        self.floating_action("network-log-latest", Icon::ChevronUp, label)
            .role(Role::Button)
            .aria_label(label)
    }
}

impl NetworkPage {
    pub fn show_latest_action(&self, progress: f32) -> bool {
        self.tab == NetworkTab::Logs && progress == self.tab.position() && !self.at_latest()
    }

    pub(super) fn sync_journal(&self, peers: &[NetworkPeer<'_>]) {
        let mut cache_ref = self.journal_cache.borrow_mut();
        let cache = &mut *cache_ref;
        let peers_changed = peers.len() != cache.last_peers.len()
            || peers
                .iter()
                .zip(&cache.last_peers)
                .any(|(p, (k, n))| p.key != k || p.name != n);
        if peers_changed {
            cache.last_peers = peers
                .iter()
                .map(|p| (p.key.to_owned(), p.name.to_owned()))
                .collect();
            cache.base_names = routes::device_names(peers)
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect();
            let names_changed = cache.rebuild_names(&self.entries);
            if names_changed && !cache.dirty {
                if !self.log_query.is_empty() {
                    cache.dirty = true;
                } else {
                    let sources = &cache.sources;
                    for row in Rc::make_mut(&mut cache.rows) {
                        row.source = match row.peer.as_deref().and_then(|id| sources.get(id)) {
                            Some(name) => name.display.clone(),
                            None => SharedString::new_static("Local"),
                        };
                    }
                }
            }
        } else if cache.names_dirty {
            cache.rebuild_names(&self.entries);
        }

        if cache.dirty {
            let sources = &cache.sources;
            let rows = Rc::make_mut(&mut cache.rows);
            rows.clear();
            for entry in self.entries.iter().rev() {
                if !self.matches_event(&entry.event) {
                    continue;
                }
                let (display, lower) = match entry
                    .event
                    .connection
                    .as_ref()
                    .and_then(|k| sources.get(k.peer.as_str()))
                {
                    Some(name) => (name.display.clone(), name.lower.as_str()),
                    None => (SharedString::new_static("Local"), "local"),
                };
                if entry.matches_search(&self.log_query, lower) {
                    rows.push_back(CachedLogRow::from_entry(entry, display));
                }
            }
            let count = rows.len();
            cache.dirty = false;
            self.journal_list
                .reset_with_uniform_height(count, ESTIMATED_LOG_ROW_HEIGHT);
            self.journal_clearance.set(false);
        }
    }

    pub(super) fn log_view(
        &self,
        peers: &[NetworkPeer<'_>],
        notice: Option<&str>,
        search: &Entity<Input>,
        controls: &Controls,
    ) -> Div {
        let ui = controls.ui;
        self.sync_journal(peers);
        let (devices, rows) = {
            let cache = self.journal_cache.borrow();
            let devices = controls.device_filter(
                "network-log-device",
                &self.device,
                &cache.device_names,
                NetworkAction::Device,
            );
            (devices, Rc::clone(&cache.rows))
        };
        let level_action = controls.action.clone();
        let levels = Select::new("network-log-level", self.min_level, move |level: &Level, w, cx| {
            level_action(NetworkAction::MinLevel(*level), w, cx)
        })
        .option(Level::Debug, "Debug")
        .option(Level::Info, "Info")
        .option(Level::Warn, "Warn");
        let visible_count = rows.len();
        let clear = controls.action.clone();
        let filters = FilterToolbar::new("network-log-filters", "Log filters", search,
            usize::from(self.device.is_some()) + usize::from(self.min_level != Level::Debug))
            .group("Device", devices)
            .group("Minimum level", levels)
            .clear(move |w, cx| clear(NetworkAction::ClearLogFilters, w, cx))
            .results(visible_count, self.entries.len());
        let mut header = div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px(controls.inset())
            .py_2()
            .child(filters);
        if let Some(key) = &self.scope {
            header = header.child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_2()
                    .child(ui.caption(format!(
                        "Connection #{}   opened {}",
                        key.id,
                        time(key.opened_ms)
                    )))
                    .child(controls.button(
                        "network-log-all-links",
                        "All connections",
                        ButtonVariant::Ghost,
                        NetworkAction::AllConnections,
                    )),
            );
        }
        if let Some(notice) = notice {
            header = header.child(ui.caption(notice.to_owned()));
        }
        let body = if visible_count == 0 {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .px(controls.inset())
                .pb_4()
                .child(ui.muted("No matching log entries.").py_3())
                .into_any_element()
        } else {
            let floating_clearance = !self.at_latest();
            if floating_clearance != self.journal_clearance.replace(floating_clearance) {
                self.journal_list
                    .remeasure_items(visible_count - 1..visible_count);
            }
            let mono = controls.mono.clone();
            let inset = controls.inset();
            ListScrollArea::new(
                "network-log-entries",
                self.journal_list.clone(),
                move |ix, _, _| {
                    let Some(row) = rows.get(ix) else {
                        return Empty.into_any_element();
                    };
                    log_row(
                        row,
                        ui,
                        &mono,
                        inset,
                        ix + 1 == visible_count,
                        floating_clearance,
                    )
                },
            )
            .into_any_element()
        };
        div().size_full().flex().flex_col().child(header).child(body)
    }

    #[cfg(test)]
    pub(super) fn visible_events<'a>(
        &'a self, names: &'a BTreeMap<&str, String>,
    ) -> impl Iterator<Item = (&'a NetworkEvent, &'a str)> {
        self.entries.iter().rev().filter(|row| self.matches_event(&row.event)).filter_map(move |row| {
            let key = row.event.connection.as_ref();
            let source = key.and_then(|k| names.get(k.peer.as_str())).map_or("Local", String::as_str);
            row.matches_search(&self.log_query, &source.to_lowercase())
                .then_some((&row.event, source))
        })
    }
}

fn log_row(
    row: &CachedLogRow,
    ui: Ui,
    mono: &Font,
    inset: Pixels,
    is_last: bool,
    floating_clearance: bool,
) -> AnyElement {
    let level = match row.level {
        Level::Info => "INFO",
        Level::Warn => "WARN",
        Level::Debug => "DEBUG",
    };
    let head = div()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .child(ui.caption(row.time.clone()).font(mono.clone()).flex_none())
        .child(
            div()
                .text_role(TextRole::Caption)
                .font(mono.clone())
                .font_weight(FontWeight::SEMIBOLD)
                .when(row.level == Level::Warn, |s| {
                    s.text_color(rgb(ui.colors.warning))
                })
                .child(level),
        )
        .child(ui.caption(row.source.clone()).min_w_0().truncate());
    let body = div()
        .text_role(TextRole::Caption)
        .font(mono.clone())
        .child(row.body.clone());
    let entry = div()
        .w_full()
        .min_w_0()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(2.))
        .py(px(7.))
        .border_t_1()
        .border_color(rgb(ui.colors.border))
        .child(head)
        .child(body);
    div()
        .w_full()
        .min_w_0()
        .px(inset)
        .when(is_last, |wrapper| {
            if floating_clearance {
                wrapper.pb(FLOATING_ACTION_CLEARANCE)
            } else {
                wrapper.pb_4()
            }
        })
        .child(entry)
        .into_any_element()
}
