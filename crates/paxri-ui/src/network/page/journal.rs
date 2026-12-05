use super::{Controls, LogFilter, NetworkAction, NetworkPage, time};
use crate::{
    components::{ButtonVariant, FilterToolbar, ScrollArea, Select, input::Input},
    network::{NetworkPeer, matches_query},
    theme::{TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
use paxri_core::network_log::{Level, NetworkEvent};
use std::{cell::Cell, collections::BTreeMap};

impl NetworkPage {
    pub(super) fn log_view(
        &self,
        peers: &[NetworkPeer<'_>],
        notice: Option<&str>,
        search: &Entity<Input>,
        controls: &Controls,
    ) -> Div {
        let ui = controls.ui;
        let mut names = BTreeMap::new();
        for peer in peers {
            names.insert(peer.key, peer.name.to_owned());
        }
        for id in self
            .entries
            .iter()
            .filter_map(|e| e.connection.as_ref().map(|c| c.peer.as_str()))
            .chain(self.device.as_deref())
        {
            names
                .entry(id)
                .or_insert_with(|| id.chars().take(12).collect());
        }
        let device_action = controls.action.clone();
        let mut devices = Select::new(
            "network-log-device",
            Some(self.device.clone()),
            move |v: &Option<String>, w, cx| device_action(NetworkAction::Device(v.clone()), w, cx),
        )
        .option(None, "All devices");
        let mut options: Vec<_> = names.iter().collect();
        options.sort_by_key(|(_, name)| *name);
        for (&id, name) in options {
            devices = devices.option(Some(id.to_owned()), name.clone());
        }
        let filter_action = controls.action.clone();
        let filter = Select::new(
            "network-log-filter",
            self.filter,
            move |value: &LogFilter, w, cx| filter_action(NetworkAction::Filter(*value), w, cx),
        )
        .option(LogFilter::All, "All events")
        .option(LogFilter::Warnings, "Warnings")
        .option(LogFilter::Routes, "Route selections");
        let output_action = controls.action.clone();
        let output = Select::new("network-log-output", self.raw,
            move |raw: &bool, w, cx| output_action(NetworkAction::Raw(*raw), w, cx))
            .option(false, "Formatted")
            .option(true, "Raw output");
        let visible: Vec<_> = self.visible_events(&names).collect();
        let clear = controls.action.clone();
        let filters = FilterToolbar::new("network-log-filters", "Log filters", search,
            usize::from(self.device.is_some()) + usize::from(self.filter != LogFilter::All))
            .group("Device", devices)
            .group("Show", filter)
            .group("Output", output)
            .clear(move |w, cx| clear(NetworkAction::ClearLogFilters, w, cx))
            .results(visible.len(), self.entries.len());
        let toolbar = div().flex().items_center().gap_2()
            .child(div().min_w_0().flex_1().child(filters))
            .when(!self.at_latest(), |bar| bar.child(controls.button(
                "network-log-latest", "Go to latest", ButtonVariant::Ghost, NetworkAction::Latest,
            )));
        let mut header = div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px(controls.inset())
            .py_2()
            .child(toolbar);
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
        let mut list = div()
            .flex()
            .flex_col()
            .min_w_0()
            .px(controls.inset())
            .pb_4();
        if visible.is_empty() {
            list = list.child(ui.muted("No matching log entries.").py_3());
        }
        let ids = visible.iter().map(|(event, _)| event.seq).collect();
        for (row, source) in visible {
            list = list.child(self.log_row(row, source, controls));
        }
        list = self.anchor_log_rows(list, ids);
        div().size_full().flex().flex_col().child(header).child(
            ScrollArea::new("network-log-entries", list).with_handle(self.journal_scroll.clone()),
        )
    }

    pub(super) fn visible_events<'a>(
        &'a self, names: &'a BTreeMap<&str, String>,
    ) -> impl Iterator<Item = (&'a NetworkEvent, &'a str)> {
        self.entries.iter().rev().filter(|row| self.matches_event(row)).filter_map(move |row| {
            let key = row.connection.as_ref();
            let source = key.and_then(|k| names.get(k.peer.as_str())).map_or("Local", String::as_str);
            matches_query(&self.log_query, || {
                let connection = key.map(|k| format!("{} #{}", k.peer, k.id)).unwrap_or_default();
                format!("{} {:?} {:?} {source} {connection} {}", time(row.time_ms), row.level, row.kind, row.message)
            }).then_some((row, source))
        })
    }

    // Keep the first visible event at its pixel offset when new, variable-height rows arrive.
    fn anchor_log_rows(&self, list: Div, ids: Vec<u64>) -> Div {
        let previous = self.journal_rows.replace(ids);
        if self.at_latest() { return list; }
        let handle = self.journal_scroll.clone();
        let (old_index, inset) = handle.logical_scroll_top();
        let Some(old_id) = previous.get(old_index) else { return list; };
        let rows = self.journal_rows.borrow();
        let Some(last) = rows.len().checked_sub(1) else { return list; };
        let index = rows.partition_point(|id| id > old_id).min(last);
        if index == old_index && rows.get(index) == Some(old_id) { return list; }
        let pending = Cell::new(true);
        list.on_children_prepainted(move |_, window, _| {
            if pending.replace(false) && let Some(row) = handle.bounds_for_item(index) {
                let y = (handle.bounds().top() + inset - row.top()).clamp(-handle.max_offset().y, px(0.));
                handle.set_offset(point(handle.offset().x, y));
                window.request_animation_frame();
            }
        })
    }

    fn log_row(&self, row: &NetworkEvent, source: &str, controls: &Controls) -> Div {
        let ui = controls.ui;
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
            .child(
                ui.caption(time(row.time_ms))
                    .font(controls.mono.clone())
                    .flex_none(),
            )
            .child(
                div()
                    .text_role(TextRole::Caption)
                    .font(controls.mono.clone())
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(row.level == Level::Warn, |s| {
                        s.text_color(rgb(ui.colors.warning))
                    })
                    .child(level),
            )
            .child(ui.caption(source.to_owned()).min_w_0().truncate());
        let body = if self.raw {
            let connection = row
                .connection
                .as_ref()
                .map(|c| format!(" #{}", c.id))
                .unwrap_or_default();
            div()
                .text_role(TextRole::Caption)
                .font(controls.mono.clone())
                .bg(rgb(ui.colors.accent.background))
                .rounded(px(5.))
                .px_2()
                .py_1()
                .child(format!("{:?}{connection}  {}", row.kind, row.message))
        } else {
            div().text_role(TextRole::Body).child(row.message.clone())
        };
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .py(px(9.))
            .border_t_1()
            .border_color(rgb(ui.colors.border))
            .child(head)
            .child(body)
    }
}
