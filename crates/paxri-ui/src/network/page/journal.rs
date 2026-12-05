use super::{Controls, LogFilter, NetworkAction, NetworkPage, time};
use crate::{
    components::{ButtonVariant, Icon, ScrollArea, Select},
    network::NetworkPeer,
    theme::{TextRole, TypographyExt},
};
use gpui::{prelude::*, *};
use paxri_core::network_log::{Level, NetworkEvent};
use std::collections::BTreeMap;

impl NetworkPage {
    pub(super) fn log_view(
        &self,
        peers: &[NetworkPeer<'_>],
        notice: Option<&str>,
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
        let field = |label: &'static str, width: f32, select: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(div().flex_none().text_role(TextRole::Label).child(label))
                .child(div().min_w_0().w(px(width)).child(select))
        };
        let toggle = controls.action.clone();
        let checkbox = div()
            .id("network-log-raw")
            .role(Role::CheckBox)
            .aria_label("Raw output")
            .aria_toggled(self.raw.into())
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .flex_none()
            .min_h(px(if controls.compact { 42. } else { 32. }))
            .flex()
            .items_center()
            .gap_2()
            .focus_visible(|s| s.bg(rgb(ui.colors.accent.background)))
            .on_click(move |_, w, cx| toggle(NetworkAction::Raw, w, cx))
            .child(
                div()
                    .size(px(16.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_sm()
                    .border_1()
                    .border_color(rgb(ui.colors.input_border))
                    .when(self.raw, |s| {
                        s.bg(rgb(ui.colors.primary.background))
                            .border_color(rgb(ui.colors.primary.background))
                            .text_color(rgb(ui.colors.primary.foreground))
                            .child(Icon::Check.draw(12.))
                    }),
            )
            .child(div().text_role(TextRole::Label).child("Raw output"));
        let filter_width = if controls.compact && self.filter != LogFilter::Routes {
            112.
        } else {
            138.
        };
        let mut toolbar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(if controls.compact { 10. } else { 18. }))
            .gap_y_1()
            .child(field(
                "Device",
                if controls.compact { 112. } else { 154. },
                devices.into_any_element(),
            ))
            .child(field("Show", filter_width, filter.into_any_element()))
            .child(checkbox);
        if !self.at_bottom() {
            toolbar = toolbar.child(controls.button(
                "network-log-latest",
                "Go to latest",
                ButtonVariant::Ghost,
                NetworkAction::Latest,
            ));
        }
        let mut header = div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px(controls.inset())
            .pt(px(14.))
            .pb(px(8.))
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
        let mut visible = self
            .entries
            .iter()
            .filter(|e| self.matches_event(e))
            .peekable();
        if visible.peek().is_none() {
            list = list.child(ui.muted("No matching log entries.").py_3());
        }
        for row in visible {
            let source = row
                .connection
                .as_ref()
                .and_then(|c| names.get(c.peer.as_str()))
                .map(String::as_str)
                .unwrap_or("Local");
            list = list.child(self.log_row(row, source, controls));
        }
        div().size_full().flex().flex_col().child(header).child(
            ScrollArea::new("network-log-entries", list).with_handle(self.journal_scroll.clone()),
        )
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
