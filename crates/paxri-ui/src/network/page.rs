use super::NetworkOverview;
use crate::components::{ButtonVariant, ScrollArea, Ui};
mod connections;
mod journal;

use gpui::{prelude::*, *};
use paxri_core::network_log::{CAPACITY, ConnectionKey, EventKind, Level, NetworkEvent};
use std::{cell::Cell, collections::VecDeque, rc::Rc};

#[derive(Clone)]
pub enum NetworkAction {
    Tab(bool),
    Logs(ConnectionKey),
    AllConnections,
    Device(Option<String>),
    Filter(LogFilter),
    Raw,
    Latest,
    Inventory,
    Refresh,
    Expand { peer: String, link: String },
    Collapse,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum LogFilter {
    #[default]
    All,
    Warnings,
    Routes,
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
    pub logs: bool,
    scope: Option<ConnectionKey>,
    device: Option<String>,
    expanded: Option<ExpandedConnection>,
    inventory: bool,
    filter: LogFilter,
    raw: bool,
    entries: VecDeque<NetworkEvent>,
    journal_scroll: ScrollHandle,
}

impl NetworkPage {
    pub fn open_peer(&mut self, peer: String) {
        self.logs = false;
        self.expanded = Some(ExpandedConnection {
            peer: peer.clone(),
            link: None,
        });
        self.reveal_peer.set(true);
        self.apply(NetworkAction::Device(Some(peer)));
        self.filter = LogFilter::All;
    }

    fn expanded_peer(&self) -> Option<&str> {
        self.expanded
            .as_ref()
            .filter(|_| !self.logs)
            .map(|e| e.peer.as_str())
    }

    pub fn apply(&mut self, action: NetworkAction) {
        match action {
            NetworkAction::Tab(logs) => self.logs = logs,
            NetworkAction::Logs(key) => {
                self.device = Some(key.peer.clone());
                self.scope = Some(key);
                self.logs = true;
                self.filter = LogFilter::All;
                self.journal_scroll.scroll_to_bottom();
            }
            NetworkAction::AllConnections => self.scope = None,
            NetworkAction::Device(device) => {
                self.device = device;
                self.scope = None;
            }
            NetworkAction::Raw => self.raw = !self.raw,
            NetworkAction::Filter(filter) => self.filter = filter,
            NetworkAction::Inventory => self.inventory = !self.inventory,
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
            NetworkAction::Latest => self.journal_scroll.scroll_to_bottom(),
            NetworkAction::Refresh => {}
        }
    }

    fn at_bottom(&self) -> bool {
        self.journal_scroll.max_offset().y + self.journal_scroll.offset().y <= px(2.)
    }

    pub fn receive(&mut self, rows: impl IntoIterator<Item = NetworkEvent>, reset: bool) {
        let follow = self.at_bottom();
        if reset {
            self.entries.clear();
        }
        let mut changed = reset;
        for row in rows {
            if self.entries.back().is_some_and(|last| last.seq >= row.seq) {
                continue;
            }
            if self.entries.len() == CAPACITY {
                self.entries.pop_front();
            }
            self.entries.push_back(row);
            changed = true;
        }
        if changed && follow {
            self.journal_scroll.scroll_to_bottom();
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
            && match self.filter {
                LogFilter::All => true,
                LogFilter::Warnings => event.level == Level::Warn,
                LogFilter::Routes => event.kind == EventKind::Route,
            }
    }

    pub fn render(
        &self,
        data: NetworkOverview<'_>,
        log_notice: Option<&str>,
        progress: f32,
        width: Pixels,
        ui: Ui,
        cx: &App,
        action: impl Fn(NetworkAction, &mut Window, &mut App) + 'static,
    ) -> Div {
        let controls = Controls {
            ui,
            mono: cx
                .global::<crate::theme::fonts::MonospaceFonts>()
                .default
                .font
                .clone(),
            action: Rc::new(action),
            compact: width <= px(480.),
        };
        let progress = progress.clamp(0., 1.);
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
        if progress < 1. {
            pages = pages.child(
                sheet(-progress).child(
                    ScrollArea::new(
                        "network-status-connections",
                        self.connections(&data, log_notice, &controls),
                    )
                    .with_handle(self.connections_scroll.clone()),
                ),
            );
        }
        if progress > 0. {
            pages = pages.child(sheet(1. - progress).child(self.log_view(
                data.peers.as_deref().unwrap_or_default(),
                log_notice,
                &controls,
            )));
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(ui.separator())
            .child(pages)
    }
    fn tab_strip(&self, progress: f32, controls: &Controls) -> Stateful<Div> {
        let colors = controls.ui.colors;
        let tab = |id: &'static str, title: &'static str, logs: bool, emphasis: f32| {
            let action = controls.action.clone();
            let foreground = rgb(colors.canvas.foreground);
            div()
                .id(id)
                .role(Role::Tab)
                .aria_label(title)
                .aria_selected(self.logs == logs)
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
                .on_click(move |_, w, cx| action(NetworkAction::Tab(logs), w, cx))
                .child(title)
        };
        let underline = Rc::new(Cell::new(None));
        let measured = underline.clone();
        div()
            .on_children_prepainted(move |tabs, _, _| {
                if let [first, second, ..] = tabs.as_slice() {
                    let inset = crate::theme::SPACE_3;
                    let left = first.left() + (second.left() - first.left()) * progress + inset;
                    let right = first.right() + (second.right() - first.right()) * progress - inset;
                    measured.set(Some((left, right)));
                }
            })
            .id("network-tab-strip")
            .role(Role::TabList)
            .aria_label("Network status views")
            .relative()
            .w_full()
            .flex()
            .child(tab(
                "network-connections",
                "Connections",
                false,
                1. - progress,
            ))
            .child(tab("network-logs", "Logs", true, progress))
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
    use super::{LogFilter, NetworkAction, NetworkPage};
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
        page.apply(NetworkAction::Filter(LogFilter::Routes));
        let selected: Vec<_> = page
            .entries
            .iter()
            .filter(|e| page.matches_event(e))
            .map(|e| e.seq)
            .collect();
        assert_eq!(selected, [1]);
        page.apply(NetworkAction::AllConnections);
        assert_eq!(
            page.entries
                .iter()
                .filter(|e| page.matches_event(e))
                .count(),
            3
        );
    }

    #[test]
    fn opening_a_device_selects_its_connections_and_clears_the_previous_log_scope() {
        let mut page = NetworkPage::default();
        let previous = event(1, 7, 0, EventKind::Route);
        page.apply(NetworkAction::Logs(previous.connection.clone().unwrap()));
        page.apply(NetworkAction::Filter(LogFilter::Warnings));

        page.open_peer("other".into());
        assert_eq!(page.expanded_peer(), Some("other"));
        assert!(page.reveal_peer.get());
        assert!(!page.matches_event(&previous));
        let mut next = event(2, 8, 0, EventKind::Connection);
        next.connection.as_mut().unwrap().peer = "other".into();
        assert!(page.matches_event(&next));
        page.apply(NetworkAction::Tab(true));
        assert_eq!(page.expanded_peer(), None);
        page.apply(NetworkAction::Tab(false));
        assert_eq!(page.expanded_peer(), Some("other"));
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
