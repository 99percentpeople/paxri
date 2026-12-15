use super::*;
use paxri_core::connection::unix_time_ms;
use paxri_pages::{
    connections::{DeviceConnectionView, presence_detail},
    devices::{self, DeviceCounts},
    directory,
    network,
    settings::updates::Updates,
};
use paxri_ui::components::{
    Button,
    ButtonVariant::{Destructive, Ghost, Secondary},
    Dropdown, DropdownContent, DropdownState, DropdownTrigger, FLOATING_ACTION_CLEARANCE, Icon, ListState,
    ModalDialog, ScrollArea, ScrollMetrics, ScrollSource, Scrollbar, floating_corner,
};
use paxri_ui::terminal::display;
use paxri_ui::theme::{PANEL_RADIUS, TextRole, TypographyExt};

#[derive(PartialEq)]
pub(super) enum FloatingAction {
    Pair,
    NewTerminal(String),
    Sessions(Vec<directory::DeviceOption>),
    AddForward,
    LatestLog,
}

fn app_bar_height(window: &Window) -> f32 {
    // Keep room for both title lines when the system accessibility text size increases.
    (2.75 * f32::from(window.rem_size()) + 8.).max(56.)
}


fn keybar_height(window: &Window, keys: &KeybarSettings, bottom: f32) -> f32 {
    let top = EDGES.lock().unwrap()[1];
    let available = f32::from(window.viewport_size().height) - top - bottom - app_bar_height(window);
    (keys.rows.len() as f32 * f32::from(keys.row_height)).min((available * 0.45).max(0.))
}

pub(super) fn initial_size(window: &Window, cell: CellSize, keys: &KeybarSettings) -> GridSize {
    let [left, top, right, bottom] = *EDGES.lock().unwrap();
    let available = window.viewport_size();
    GridSize::from_viewport(
        size(
            available.width - px(left + right),
            available.height - px(top + bottom + app_bar_height(window) + keybar_height(window, keys, bottom)),
        ),
        cell,
    )
}

#[derive(Clone)]
struct TerminalHistory {
    active: bool,
    mobile: Entity<Mobile>,
    id: u64,
}

impl ScrollSource for TerminalHistory {
    fn thumb_hit_bounds(&self, bounds: Option<Bounds<Pixels>>) {
        if self.active {
            super::touch::set_history_thumb(self.id, bounds);
        }
    }

    fn metrics(&self, cx: &App) -> ScrollMetrics {
        self.mobile
            .read(cx)
            .sessions
            .get(&self.id)
            .map_or_else(
                || ScrollMetrics::new(0., 0., 0.),
                |s| s.screen.scroll_metrics(),
            )
    }

    fn scroll_to(&self, offset: f32, cx: &mut App) {
        self.mobile.update(cx, |this, cx| {
            if let Some(s) = this.sessions.get_mut(&self.id)
                && s.screen.scroll_to_offset(offset)
            {
                cx.notify();
            }
        });
    }
}

impl Page {
    // Controls keep their keyed state when a moving sheet becomes the resting page.
    fn sheet_id(&self) -> ElementId {
        match self {
            Self::Devices => "devices-page".into(),
            Self::Network => "network-status-page".into(),
            Self::Settings => "settings-page".into(),
            Self::TermuxGuide { .. } => "termux-guide-page".into(),
            Self::SettingsCategory(section) => (ElementId::from("settings-page"), section.title).into(),
            Self::Terminal(id) => ("terminal-page", *id).into(),
            Self::Peer(peer) => (ElementId::from("peer-page"), peer.clone()).into(),
            Self::Sessions(peer) => (ElementId::from("sessions-page"), peer.clone().unwrap_or_default()).into(),
            Self::Forwards(peer) => (ElementId::from("forwards-page"), peer.clone().unwrap_or_default()).into(),
            Self::ForwardEdit { owner, scope } => {
                let scope = ElementId::from((ElementId::from("forward-editor"), scope.clone().unwrap_or_default()));
                (scope, owner.clone().unwrap_or_default()).into()
            }
        }
    }
}

impl Mobile {
    fn app_bar_icon_button(ui: Ui, id: &'static str, icon: Icon, label: &'static str) -> Button {
        ui.button(Ghost, id, icon.draw(22.))
            .touch_icon()
            .tooltip(paxri_ui::components::tooltip(label.into()))
            .role(Role::Button)
            .aria_label(label)
    }

    pub(super) fn app_bar_save_button(
        ui: Ui,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        save: fn(&mut Self, &mut Context<Self>),
        cx: &Context<Self>,
    ) -> AnyElement {
        let button = Self::app_bar_icon_button(ui, id, Icon::Check, label);
        if enabled {
            button.on_click(cx.listener(move |this, _, _, cx| save(this, cx))).into_any_element()
        } else {
            button.disabled(true).into_any_element()
        }
    }

    fn app_bar(&self, page: &Page, session_subtitle: Option<String>, ui: Ui, window: &Window, cx: &Context<Self>) -> Div {
        let (title, subtitle, back, end) = match page {
            Page::Devices => {
                let total = self.peers.len();
                let connected = self
                    .peers
                    .keys()
                    .filter(|id| self.presence.online(id))
                    .count();
                let subtitle = match &self.gateway_status {
                    GatewayStatus::Stopped => Some("Gateway stopped".to_owned()),
                    GatewayStatus::Starting => Some("Starting gateway…".to_owned()),
                    GatewayStatus::Stopping => Some("Stopping gateway…".to_owned()),
                    GatewayStatus::Restarting => Some("Restarting gateway…".to_owned()),
                    GatewayStatus::Failed(_) => Some("Gateway offline".to_owned()),
                    GatewayStatus::Running { .. } => {
                        (self.client.is_some() && total > 0)
                            .then(|| format!("{connected} of {total} connected"))
                    }
                };
                (SharedString::from("Devices"), subtitle, None, None)
            }
            Page::Sessions(origin) => (
                "Sessions".into(),
                session_subtitle,
                origin.as_ref().map(|_| "Back to device details"),
                None,
            ),
            Page::Peer(id) => (
                SharedString::from("Device"),
                None,
                Some("Back to devices"),
                Some(self.device_actions(id, ui, cx)),
            ),
            Page::ForwardEdit { owner, .. } => (
                (if self.rule_form.existing.is_some() {
                    "Edit forwarding rule"
                } else {
                    "New forwarding rule"
                })
                .into(),
                None,
                Some("Back to forwarding rules"),
                Some(self.save_rule_button(owner.as_deref(), ui, cx)),
            ),
            Page::Forwards(peer) => (
                "Port forwarding".into(),
                self.forwards_subtitle(cx),
                peer.as_ref().map(|_| "Back to device details"),
                None,
            ),
            Page::Network => (SharedString::from("Network status"), None, None, None),
            Page::Settings => (SharedString::from("Settings"), None, None, None),
            Page::TermuxGuide { .. } => (
                "Termux".into(), None, Some("Back to terminal settings"), None,
            ),
            Page::SettingsCategory(paxri_pages::settings::catalog::SHELL_EDITOR) => (
                self.shell_form.as_ref().map_or("Shell profile", |form| form.read(cx).title()).into(),
                None,
                Some("Back to terminal settings"),
                self.save_shell_button(ui, cx),
            ),
            Page::SettingsCategory(section) => (
                SharedString::from(section.title),
                section.table.heading_label().map(|label| label.to_string()),
                Some(
                    if matches!(
                        *section,
                        keybar::SECTION | paxri_pages::settings::catalog::SHORTCUTS
                    ) {
                        "Back to terminal settings"
                    } else {
                        "Back to settings"
                    },
                ),
                None,
            ),
            Page::Terminal(id) => {
                let id = *id;
                let session = &self.sessions[&id];
                let (title, subtitle) = self.session_labels(id, cx);
                let action = match self
                    .session_state(id)
                    .map_or(SessionAction::Close, SessionState::action)
                {
                    SessionAction::End => {
                        let menu = self.session_menu(
                            &session.peer,
                            session.key,
                            title.clone(),
                            Some(SessionAction::End),
                            Some(id),
                            cx,
                        );
                        Some(
                            ui.actions_menu("terminal-actions", "Terminal actions".into(), menu)
                                .touch_trigger()
                                .into_any_element(),
                        )
                    }
                    SessionAction::Cancel => Some(
                        Self::app_bar_icon_button(ui, "cancel-session", Icon::Close, "Cancel session")
                            .on_click(cx.listener(move |this, _, _, cx| this.end_session(id, cx)))
                            .into_any_element(),
                    ),
                    SessionAction::Close => Some(
                        Self::app_bar_icon_button(ui, "close-session", Icon::Close, "Close session")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_session(id, cx);
                                cx.notify();
                            }))
                            .into_any_element(),
                    ),
                };
                (
                    title,
                    Some(subtitle),
                    Some(if matches!(self.terminal_return, Page::Sessions(_)) { "Back to sessions" } else { "Back to device details" }),
                    action,
                )
            }
        };
        let terminal_bell = matches!(page, Page::Terminal(id) if self.sessions.get(id).is_some_and(|s| s.bell.is_ringing()));
        div()
            .w_full()
            .h(px(app_bar_height(window)))
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .pl(px(4.))
            .pr_3()
            .border_b_1()
            .border_color(rgb(ui.colors.border))
            .bg(rgb(ui.colors.card))
            .child(match back {
                Some(label) => Self::app_bar_icon_button(ui, "back", Icon::ArrowLeft, label)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.back(cx);
                        cx.notify();
                    })),
                None => Self::app_bar_icon_button(ui, "open-navigation", Icon::Menu, "Open navigation menu")
                    .aria_expanded(self.drawer.open)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dismiss_keyboard(Some(window), cx);
                        this.drawer.set_open(true);
                        this.sync_back(cx);
                        cx.notify();
                    })),
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .when(terminal_bell, |row| row.child(Icon::Bell.draw(16.)))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_role(TextRole::Title)
                                    .child(title),
                            ),
                    )
                    .when_some(subtitle, |labels, subtitle| {
                        labels.child(ui.caption(subtitle).truncate())
                    }),
            )
            .children(end)
    }

    fn pairing_actions(ui: Ui, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = DropdownState::local("pair-device-menu".into(), window, cx);
        let menu = state.read(cx);
        let label = if menu.is_open() { "Close pairing menu" } else { "Pair device" };
        let trigger = ui.floating_menu_toggle("pair-device", label, menu, window, cx);
        let code_view = cx.weak_entity();
        let scan_view = cx.weak_entity();
        let content = DropdownContent::new()
            .icon_item("enter-code", Icon::Pencil, "Enter pairing code", move |window, cx| {
                let _ = code_view.update(cx, |this, cx| this.open_pair_code_modal(window, cx));
            })
            .icon_item("scan-qr", Icon::ScanQr, "Scan QR code", move |_, cx| {
                let _ = scan_view.update(cx, |this, cx| {
                    if let Err(error) = activity_action(&this.android, ActivityAction::Scan) {
                        Toast::show(error, this.window, cx);
                    }
                });
            });
        Dropdown::new(&state, DropdownTrigger::new(trigger), content).above_end().into_any_element()
    }

    fn device_counts(&self, id: &str) -> DeviceCounts {
        let peer = &self.peers[id];
        let sessions = if !peer.supports_shell() {
            Some(0)
        } else if self.presence.online(id) && !self.session_list_errors.contains(id) {
            self.hosted.get(id).map(Vec::len)
        } else { None };
        let forwards = if !peer.supports_forward_rules() { Some(0) }
            else if self.presence.online(id) { self.forwards.count(id) }
            else { None };
        DeviceCounts { sessions, forwards }
    }

    fn devices(&self, ui: Ui, can_pair: bool, cx: &Context<Self>) -> Div {
        let now = unix_time_ms();
        let filters = &self.device_filters;
        let query = filters.query(cx);
        let mut peers: Vec<_> = self
            .peers
            .iter()
            .filter(|(id, peer)| {
                filters.matches(
                    &query,
                    &peer.name,
                    "",
                    id,
                    peer.platform,
                    self.peer_connection(id).phase().label(true),
                )
            })
            .map(|(id, peer)| {
                let changed = self
                    .presence
                    .changed_at
                    .get(id)
                    .copied()
                    .max(peer.last_status_change_ms);
                (id, peer, changed)
            })
            .collect();
        peers.sort_by_key(|(_, peer, changed)| (std::cmp::Reverse(*changed), &peer.name));
        let awaiting_approval = self.pairing.as_ref().filter(|p| p.cancel.is_some());
        let notice = if !peers.is_empty() || awaiting_approval.is_some() {
            None
        } else if self.gateway_status.is_transitioning() {
            Some(ListState::loading(match &self.gateway_status {
                GatewayStatus::Restarting => "Restarting gateway…",
                GatewayStatus::Stopping => "Stopping gateway…",
                _ => "Starting gateway…",
            }))
        } else if matches!(self.gateway_status, GatewayStatus::Stopped) {
            Some(
                ListState::empty(Icon::Server, "Gateway stopped")
                    .detail("Start the gateway in Settings → Gateway to connect to paired devices."),
            )
        } else if let GatewayStatus::Failed(error) = &self.gateway_status {
            Some(ListState::empty(Icon::Server, "Gateway offline").detail(error.clone()))
        } else if self.client.is_none() {
            Some(ListState::empty(Icon::Server, "Gateway unavailable"))
        } else if self.peers.is_empty() {
            let empty = ListState::empty(Icon::Monitor, "No paired devices");
            Some(if can_pair {
                empty.detail("Tap + to pair a computer.")
            } else {
                empty
            })
        } else {
            Some(ListState::filtered("No matching devices"))
        };
        let show_list = notice.is_none();
        let matched = peers.len();
        let mono = cx
            .global::<theme::fonts::MonospaceFonts>()
            .default
            .font
            .clone();
        let mut connected_cards = Vec::new();
        let mut disconnected_peers = Vec::new();
        for (id, peer, changed) in peers {
            let paths = self.presence.paths_for(id).unwrap_or_default();
            if paths.is_empty() {
                disconnected_peers.push((id.clone(), peer, changed));
            } else {
                let target = id.clone();
                connected_cards.push(devices::connected_device_card(
                    ui,
                    SharedString::from(format!("device-{id}")),
                    peer.platform,
                    peer.name.clone().into(),
                    paths,
                    &mono,
                    cx.listener(move |this, _, _, cx| {
                        this.navigate(Page::Peer(target.clone()), cx);
                        cx.notify();
                    }),
                ));
            }
        }
        let has_connected = !connected_cards.is_empty();
        let disconnected_count = disconnected_peers.len();
        let disconnected_card = (!disconnected_peers.is_empty()).then(|| {
            ui.card_list(disconnected_peers.into_iter().map(|(id, peer, changed)| {
                let target = id.clone();
                let phase = self.peer_connection(&id).phase().label(true);
                let transitioning = matches!(phase, "Connecting" | "Reconnecting");
                devices::disconnected_device_row(
                    ui,
                    SharedString::from(format!("device-{id}")),
                    peer.platform,
                    peer.name.clone().into(),
                    transitioning,
                    presence_detail(phase, now, changed),
                    cx.listener(move |this, _, _, cx| {
                        this.navigate(Page::Peer(target.clone()), cx);
                        cx.notify();
                    }),
                )
            }))
        });
        let list_content = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_3()
            .px_3()
            .pt_1()
            .pb_4()
            .when(can_pair, |list| list.pb(FLOATING_ACTION_CLEARANCE))
            .when_some(awaiting_approval, |list, pending| {
                let short_id = paxri_config::peer_id::default_prefix(&pending.peer_id);
                let row = devices::device_item(
                    ui,
                    paxri_config::DevicePlatform::Unknown,
                    format!("Device {short_id}").into(),
                    false,
                    "Waiting for approval".into(),
                );
                let cancel = ui
                    .button(Secondary, "cancel-pairing", "Cancel")
                    .role(Role::Button)
                    .aria_label("Cancel pairing request")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(cancel) = this.pairing.as_mut().and_then(|p| p.cancel.take()) {
                            let _ = cancel.send(());
                            cx.notify();
                        }
                    }));
                list.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .rounded(PANEL_RADIUS)
                        .border_1()
                        .border_color(rgb(ui.colors.border))
                        .bg(rgb(ui.colors.card))
                        .px_3()
                        .py_1()
                        .child(row.trailing(cancel)),
                )
            })
            .when(!connected_cards.is_empty(), |list| {
                list.child(ui.section_heading("Connected", connected_cards.len()))
                    .children(connected_cards)
            })
            .when_some(disconnected_card, |list, card| {
                list.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .when(has_connected, |section| section.pt_1())
                        .child(ui.section_heading("Disconnected", disconnected_count))
                        .child(card),
                )
            });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .pt_2()
            .gap_2()
            .when(
                matches!(
                    self.gateway_status,
                    GatewayStatus::Stopped | GatewayStatus::Failed(_)
                ) && !self.peers.is_empty(),
                |page| {
                    page.child(
                        div()
                            .px_3()
                            .child(
                                div()
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .rounded(PANEL_RADIUS)
                                    .border_1()
                                    .border_color(rgb(ui.colors.border))
                                    .bg(rgb(ui.colors.card))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        ui.muted(match &self.gateway_status {
                                            GatewayStatus::Failed(err) => err.clone(),
                                            _ => "Gateway is stopped.".to_owned(),
                                        })
                                        .flex_1()
                                        .min_w_0(),
                                    )
                                    .child(
                                        ui.button(Secondary, "devices-start-gateway", "Start gateway")
                                            .on_click(cx.listener(|_, _, _, _| GATEWAY.start())),
                                    ),
                            ),
                    )
                },
            )
            .when(!self.peers.is_empty(), |page| {
                page.child(
                    div().px_3().child(
                        filters
                            .controls(|v| &mut v.device_filters, cx)
                            .results(matched, self.peers.len()),
                    ),
                )
            })
            .when_some(notice, |page, state| page.child(div().px_3().flex_1().flex().child(state.render(ui))))
            .when(show_list, |page| {
                page.child(ScrollArea::new("paired-devices", list_content))
            })
    }

    fn device_actions(&self, id: &str, ui: Ui, cx: &Context<Self>) -> AnyElement {
        let name = &self.peers[id].name;
        let menu_id = SharedString::from(format!("device-actions-{id}"));
        let reconnect_id = id.to_owned();
        let reconnect_name = name.clone();
        let reconnect_view = cx.weak_entity();
        let id = id.to_owned();
        let view = cx.weak_entity();
        devices::device_actions(
            ui,
            menu_id,
            name,
            move |_, cx| {
                let _ = reconnect_view.update(cx, |this, cx| {
                    this.reconnect_device(reconnect_id.clone(), reconnect_name.clone(), cx);
                });
            },
            move |_, cx| {
                let _ = view.update(cx, |this, cx| {
                    if let Some(peer) = this.peers.get(&id) {
                        this.confirm_unpair(
                            id.clone(),
                            peer.generation.clone(),
                            peer.name.clone(),
                            cx,
                        );
                    }
                });
            },
        )
        .into_any_element()
    }

    fn peer(&self, id: &str, ui: Ui, cx: &Context<Self>) -> (AnyElement, Option<FloatingAction>) {
        let peer = &self.peers[id];
        let counts = self.device_counts(id);
        let live = self.client.is_some() && self.gateway_status.is_running();
        let mono = cx
            .global::<theme::fonts::MonospaceFonts>()
            .default
            .font
            .clone();
        let conn_view = cx.weak_entity();
        let dev_view = cx.weak_entity();
        let log_peer = id.to_owned();
        let connection = self.connection_history.device_section(
            DeviceConnectionView {
                peer_id: id,
                paths: self.presence.paths_for(id).unwrap_or_default(),
                state: self.peer_connection(id).phase().label(true),
                log_notice: (!live).then_some("Gateway offline. Showing the last received events."),
                compact: true,
                mono,
            },
            ui,
            |scope| self.network_page.recent_route_events(scope, 3),
            move |scope, _, cx| {
                let _ = conn_view.update(cx, |this, cx| {
                    this.network_search.logs.update(cx, |f, cx| f.set_text("", cx));
                    this.network_page.open_connection_logs(scope);
                    this.navigate(Page::Network, cx);
                    cx.notify();
                });
            },
            move |_, cx| {
                let _ = dev_view.update(cx, |this, cx| {
                    this.network_search.logs.update(cx, |f, cx| f.set_text("", cx));
                    this.network_page.open_device_logs(log_peer.clone());
                    this.navigate(Page::Network, cx);
                    cx.notify();
                });
            },
        );
        let edit = cx.weak_entity();
        let global = cx.weak_entity();
        let permissions = paxri_pages::settings::permissions::device_card(
            ui, &self.permissions, id,
            move |change, _, cx| {
                let _ = edit.update(cx, |this, cx| this.change_permission(change, cx));
            },
            move |_, cx| {
                let _ = global.update(cx, |this, cx| {
                    this.navigate(Page::SettingsCategory(paxri_pages::settings::catalog::PERMISSIONS), cx);
                    cx.notify();
                });
            },
        );
        let can_connect = self.presence.online(id) && peer.supports_shell();
        let sessions_peer = id.to_owned();
        let forwards_peer = id.to_owned();
        let body = div()
            .px(px(18.))
            .flex()
            .flex_col()
            .gap_4()
            .pt_4()
            .pb_4()
            .when(can_connect, |page| page.pb(FLOATING_ACTION_CLEARANCE))
            .child(devices::device_heading(
                ui,
                None,
                peer.name.clone().into(),
                peer.platform,
                Some((id, self.short_peer_id(id))),
            ))
            .child(devices::device_detail_sections(
                ui,
                connection,
                Some(permissions),
                counts,
                peer.supports_forward_rules(),
                cx.listener(move |this, _, _, cx| {
                    this.show_sessions(Some(sessions_peer.clone()), cx)
                }),
                cx.listener(move |this, _, _, cx| {
                    this.navigate(Page::Forwards(Some(forwards_peer.clone())), cx);
                    cx.notify();
                }),
            ));
        let page = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(ScrollArea::new("device-page", body));
        let action = can_connect.then(|| FloatingAction::NewTerminal(id.to_owned()));
        (page.into_any_element(), action)
    }

    fn keybar_reveal(&self, id: u64) -> f32 {
        self.keybar_motion.items.iter().find(|item| item.control == id).map_or(0., |item| item.amount())
    }

    fn terminal(&mut self, id: u64, active: bool, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let keybar_open = self.keybar_reveal(id);
        let edge = *KEYBOARD_EDGE.lock().unwrap();
        let toolbar = keybar_height(window, &self.keybar, edge.unwrap_or(self.bottom_inset));
        let connected = self.session_connected(id);
        let s = self.sessions.get_mut(&id).expect("active terminal session");
        let appearance = theme::current(cx).terminal;
        let background = s.screen.sync_appearance(Ui::new(window, cx).colors, &appearance);
        let cursor_shape = s
            .screen
            .cursor_for_paint(connected, !s.composing.text.is_empty(), window, cx);
        let indicator_color = s.screen.palette.surface.foreground;
        let view = cx.entity();
        let sizing = view.clone();
        let history = TerminalHistory {
            active,
            mobile: view.clone(),
            id,
        };
        let screen = canvas(
            move |bounds, window, cx| {
                let scale = window.scale_factor();
                let area = [
                    bounds.origin.x,
                    bounds.origin.y,
                    bounds.size.width,
                    bounds.size.height,
                ]
                .map(|v| (f32::from(v) * scale).round() as i32);
                sizing.update(cx, |this, cx| {
                    if !active { return; }
                    if this.modal.is_some() || this.route.is_active() || keybar_open < 1. {
                        this.set_touch_area(0, [0; 4], false);
                        this.selection_handles = None;
                        return;
                    }
                    // The visible canvas tracks the IME. Keep the PTY and
                    // selection window at their previous size until it settles.
                    if edge.is_some() { return; }
                    let touchable = !DropdownState::has_open(cx);
                    this.set_touch_area(id, area, touchable);
                    let connected = this.session_connected(id);
                    if let Some(s) = this.sessions.get_mut(&id) {
                        let grid = GridSize::from_viewport(bounds.size, s.screen.font.cell);
                        if s.screen.resize(grid) {
                            let _ = s.input.send(Frame::Resize(PtySize {
                                rows: grid.rows,
                                cols: grid.cols,
                            }));
                        }
                        let handles = s.handle_positions(scale);
                        if this.selection_handles != Some((id, handles, connected))
                            && activity_action(&this.android, ActivityAction::SelectionHandles(id, handles, connected)).is_ok()
                        {
                            this.selection_handles = Some((id, handles, connected));
                        }
                        // The IME binds to the session registered by set_touch_area above.
                        if this.keyboard_on_entry == Some(id) && connected && touchable
                            && !this.drawer.open && *ACTIVITY_VISIBLE.borrow()
                        {
                            this.keyboard_on_entry = None;
                            this.show_terminal_keyboard(id);
                        }
                    }
                })
            },
            move |bounds, _, window, cx| {
                view.update(cx, |this, cx| {
                    if let Some(s) = this.sessions.get(&id) {
                        let marked = (!s.composing.text.is_empty()).then_some(&s.composing);
                        display::paint(
                            &s.screen,
                            bounds,
                            marked,
                            cursor_shape,
                            None,
                            s.screen.palette,
                            window,
                            cx,
                        );
                    }
                })
            },
        )
        .size_full();
        let grid = div()
            .id("terminal")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(background))
            .child(screen)
            .child(
                Scrollbar::vertical(("terminal-history", id), history).color(indicator_color),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(grid)
            .child(div().h(px(toolbar)).flex_none().bg(rgb(background)))
    }
    fn modal_overlay(&self, ui: Ui, progress: f32, cx: &Context<Self>) -> Option<AnyElement> {
        let modal = self.modal.as_ref()?;
        let cancel = cx.listener(|this, _: &(), window, cx| this.dismiss_modal(Some(window), cx));
        let on_cancel = move |window: &mut Window, cx: &mut App| cancel(&(), window, cx);
        let dialog = match modal {
            Modal::InstallUpdate(package) => {
                use paxri_pages::settings::updates;
                let item = package.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    this.dismiss_modal(Some(window), cx);
                    Updates::accept_install(this, item.clone(), cx);
                });
                ModalDialog::new(
                    "install-update-modal",
                    updates::INSTALL_TITLE,
                    updates::install_body(ui, package),
                    updates::INSTALL_LABEL,
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
                .confirm_variant(Destructive)
            }
            Modal::ResetAppSettings => {
                use paxri_pages::settings::about;
                let confirm = cx.listener(|this, _: &(), window, cx| {
                    if this.modal_motion.is_open()
                        && this.change_gui(paxri_config::gui::GuiChange::Reset, cx)
                    {
                        this.dismiss_modal(Some(window), cx);
                    }
                });
                ModalDialog::new(
                    "reset-app-modal",
                    about::RESET_TITLE,
                    about::reset_body(ui),
                    about::RESET_LABEL,
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
                .confirm_variant(Destructive)
            }
            Modal::Unpair {
                id,
                generation,
                name,
            } => {
                let id = id.clone();
                let generation = generation.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    this.dismiss_modal(Some(window), cx);
                    this.unpair_device(id.clone(), generation.clone(), cx);
                });
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(format!("Unpair this device and {name}?"))
                    .child(ui.muted(
                        "Active connections will close. This device tries to notify the other device for up to two minutes.",
                    ));
                ModalDialog::new(
                    "unpair-modal",
                    "Unpair device?",
                    body,
                    "Unpair device",
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
                .confirm_variant(Destructive)
            }
            Modal::DeleteShellProfile(profile) => {
                let previous = profile.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    let change = paxri_config::startup::GatewayChange::ShellProfile {
                        previous: Some(previous.clone()), profile: None, select: false,
                    };
                    if this.modal_motion.is_open() && this.change_gateway(change, cx) {
                        this.dismiss_modal(Some(window), cx);
                    }
                });
                ModalDialog::new(
                    "delete-shell-profile",
                    "Delete shell profile?",
                    paxri_pages::settings::terminal::ShellForm::delete_body(profile, &self.gateway_policy.shell, ui),
                    "Delete",
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
                .confirm_variant(Destructive)
            }
            Modal::RemoveForward { owner, name, route } => {
                let owner = owner.clone();
                let rule_name = name.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    this.dismiss_modal(Some(window), cx);
                    this.remove_forward(&owner, rule_name.clone(), cx);
                });
                let body = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_role(TextRole::Label).child(name.clone()))
                    .child(ui.muted(route.clone()));
                ModalDialog::new(
                    "remove-forward-modal",
                    "Remove forwarding rule?",
                    body,
                    "Remove rule",
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
                .confirm_variant(Destructive)
            }
            Modal::PairCode { input } => {
                let submit_input = input.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    let code = submit_input.read(cx).text().trim().to_owned();
                    if this.submit_pair_code(code, cx) {
                        this.dismiss_modal(Some(window), cx);
                    }
                });
                ModalDialog::new(
                    "pair-code-modal",
                    "Pair a computer",
                    div().w_full().child(input.clone()),
                    "Pair",
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
            }
            Modal::RenameSession { peer, key, input } => {
                let peer = peer.clone();
                let key = *key;
                let submit_input = input.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    let name = submit_input.read(cx).text().to_owned();
                    this.dismiss_modal(Some(window), cx);
                    this.rename_session(peer.clone(), key, name, cx);
                });
                ModalDialog::new(
                    "rename-session-modal",
                    "Rename session",
                    div().w_full().child(input.clone()),
                    "Rename",
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
            }
            Modal::OpenLink { uri } => {
                let open_uri = uri.clone();
                let copy_uri = uri.clone();
                let confirm = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    this.dismiss_modal(Some(window), cx);
                    if let Err(error) =
                        activity_action(&this.android, ActivityAction::OpenUrl(&open_uri))
                    {
                        Toast::show(error, this.window, cx);
                    }
                });
                let copy = cx.listener(move |this, _: &(), window, cx| {
                    if !this.modal_motion.is_open() { return; }
                    this.dismiss_modal(Some(window), cx);
                    match gpui_mobile::packages::clipboard::set_text(&copy_uri) {
                        Ok(()) => Toast::show("Link copied", this.window, cx),
                        Err(error) => Toast::show(error, this.window, cx),
                    }
                });
                let body = div()
                    .w_full()
                    .min_w_0()
                    .p_3()
                    .rounded(theme::CONTROL_RADIUS)
                    .border_1()
                    .border_color(rgb(ui.colors.border))
                    .bg(rgb(ui.colors.card))
                    .text_color(rgb(ui.colors.canvas.foreground))
                    .child(paxri_ui::terminal::links::wrappable_uri(uri));
                ModalDialog::new(
                    "open-link-modal",
                    "Open link",
                    body,
                    "Open",
                    move |window, cx| confirm(&(), window, cx),
                    on_cancel,
                )
                .secondary_action("Copy", move |window, cx| copy(&(), window, cx))
            }
        };
        Some(dialog.transition(progress, !self.modal_motion.is_open()).into_any_element())
    }
}

impl Render for Mobile {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let modal_progress = self.modal_motion.progress(window, cx);
        if modal_progress.is_none() && self.modal.take().is_some() {
            self.sync_back(cx);
        }
        window.set_rem_size(px(*SYSTEM_UI_REM.lock().unwrap()));
        let [left, top, right, bottom] = *EDGES.lock().unwrap();
        theme::set_safe_area(
            Edges {
                top: px(top),
                right: px(right),
                bottom: px(bottom),
                left: px(left),
            },
            cx,
        );
        if bottom > self.bottom_inset
            && let Some(bounds) = self
                .editing_input
                .as_ref()
                .and_then(|input| input.read(cx).text_bounds())
        {
            let keyboard_top = window.viewport_size().height - px(bottom);
            let overflow = bounds.bottom() + px(12.) - keyboard_top;
            if overflow > px(0.) {
                let offset = self.settings_scroll.offset();
                self.settings_scroll
                    .set_offset(point(offset.x, offset.y - overflow));
            }
        }
        self.bottom_inset = bottom;
        let ui = Ui::new(window, cx);
        let dark_icons = std::ptr::eq(ui.colors, &theme::LIGHT);
        if self.dark_system_bar_icons != Some(dark_icons) {
            match activity_action(
                &self.android,
                ActivityAction::Appearance(dark_icons),
            ) {
                Ok(()) => self.dark_system_bar_icons = Some(dark_icons),
                Err(error) => log::warn!("Setting system bar icon appearance: {error}"),
            }
        }
        let keyboard_edge = *KEYBOARD_EDGE.lock().unwrap();
        let page_sheet = |this: &mut Mobile,
                          page: &Page,
                          active: bool,
                          window: &mut Window,
                          cx: &mut Context<Self>| {
            let mut session_subtitle = None;
            let (body, floating_action) = match page.clone() {
                Page::Devices => {
                    let can_pair = this.client.is_some() && this.pairing.is_none();
                    (
                        this.devices(ui, can_pair, cx).into_any_element(),
                        can_pair.then_some(FloatingAction::Pair),
                    )
                }
                Page::Network => this.network_status(ui, window, cx),
                Page::Settings => (this.settings(None, active, ui, cx), None),
                Page::SettingsCategory(section) => (this.settings(Some(section), active, ui, cx), None),
                Page::TermuxGuide { select } => (this.termux_guide(select, active, ui, cx), None),
                Page::ForwardEdit { owner, .. } => {
                    (this.rule_editor(owner.as_deref(), active, ui, cx).into_any_element(), None)
                }
                Page::Forwards(_) => {
                    let action = this.can_add_rule(this.forward_filters.scope.device.as_deref())
                        .then_some(FloatingAction::AddForward);
                    (this.forward_list(ui, window, cx).into_any_element(), action)
                }
                Page::Sessions(_) => {
                    let (body, action, subtitle) = this.sessions_page(ui, cx);
                    session_subtitle = Some(subtitle);
                    (body, action)
                }
                Page::Peer(id) => this.peer(&id, ui, cx),
                Page::Terminal(id) => (this.terminal(id, active, window, cx).into_any_element(), None),
            };
            let sheet = div()
                .id(page.sheet_id())
                .size_full()
                .relative()
                .overflow_hidden()
                .flex()
                .flex_col()
                .pl(px(left))
                .pr(px(right))
                .pt(px(top))
                .pb(px(if matches!(page, Page::Terminal(_)) { keyboard_edge.unwrap_or(bottom) } else { bottom }))
                .bg(rgb(ui.colors.canvas.background))
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .h(px(top + app_bar_height(window)))
                        .bg(rgb(ui.colors.card)),
                )
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .child(this.app_bar(page, session_subtitle, ui, window, cx))
                        .child(body),
                );
            (sheet, floating_action)
        };
        let viewport_width = f32::from(window.viewport_size().width);
        let drawer = self.network_drag.as_ref().map_or_else(
            || self.drawer.render_position(window, cx),
            navigation::NetworkDrag::drawer_fraction,
        );
        let drawer_visible = self.drawer.is_visible(drawer);
        let drawer_width = (viewport_width - right - 56.).clamp(0., 304. + left);
        let shift = drawer_width * drawer;
        let route_frame = self.route.frame(&self.page, window, cx).and_then(|frame| {
            if self.can_render_page(&frame.under) && self.can_render_page(&frame.over) {
                Some(frame)
            } else {
                self.route.clear();
                None
            }
        });
        if route_frame.is_none() && self.page != Page::SettingsCategory(keybar::SECTION) {
            self.key_editor = None;
        }
        let mut main_screen = div()
            .id("main-screen")
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(shift))
            .w_full()
            .overflow_hidden()
            .when(drawer > 0., |screen| screen.occlude());
        let transitioning = route_frame.is_some();
        let preview = self.route.back_preview_target().filter(|_| transitioning);
        let target_session = match preview.unwrap_or(&self.page) {
            Page::Terminal(id) => Some(*id),
            _ => None,
        };
        self.keybar_motion.update(target_session, window, cx);
        let floating_action = if let Some(frame) = route_frame {
            let (under_x, under_scrim, over_x, over_opacity, slide_edge) = match frame.kind {
                RouteKind::Push => (
                    -viewport_width * navigation::ROUTE_PARALLAX * frame.progress,
                    navigation::ROUTE_SCRIM_ALPHA * frame.progress,
                    viewport_width * (1. - frame.progress),
                    1.,
                    true,
                ),
                RouteKind::Pop => (
                    -viewport_width * navigation::ROUTE_PARALLAX * (1. - frame.progress),
                    navigation::ROUTE_SCRIM_ALPHA * (1. - frame.progress),
                    viewport_width * frame.progress,
                    1.,
                    true,
                ),
                RouteKind::CrossFade => (0., 0., 0., frame.progress, false),
            };
            let (over_sheet, over_action) = page_sheet(
                self, &frame.over, frame.active_is_over, window, cx,
            );
            let under_clip_width = if slide_edge {
                over_x.clamp(0., viewport_width)
            } else {
                viewport_width
            };
            main_screen = main_screen
                .when(under_clip_width > 0., |screen| {
                    let (under_sheet, _) = page_sheet(self, &frame.under, !frame.active_is_over, window, cx);
                    screen.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(px(under_clip_width))
                            .overflow_hidden()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left(px(under_x))
                                    .w(px(viewport_width))
                                    .overflow_hidden()
                                    .child(under_sheet),
                            )
                            .when(frame.active_is_over || under_scrim > 0., |layer| {
                                layer.child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .when(frame.active_is_over, |scrim| scrim.occlude())
                                        .bg(rgba(ui.colors.modal_overlay).opacity(under_scrim)),
                                )
                            }),
                    )
                })
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(over_x))
                        .w_full()
                        .overflow_hidden()
                        .occlude()
                        .when(over_opacity < 1., |layer| layer.opacity(over_opacity))
                        .child(over_sheet)
                        .when(slide_edge && over_x > 0. && over_x < viewport_width, |layer| {
                            layer.child(navigation::edge_divider(ui, 1.))
                        })
                        .when(!frame.interactive_over, |layer| {
                            layer.child(div().absolute().inset_0().occlude())
                        }),
                );
            // Only a cancelled gesture restores the current page's action mid-transition.
            over_action.filter(|_| self.route.is_cancelling_back())
        } else {
            let current = self.page.clone();
            let (active_sheet, action) = page_sheet(self, &current, true, window, cx);
            main_screen = main_screen.child(active_sheet);
            action
        };
        // Keep one toolbar above both page sheets. It slides vertically,
        // independently of the page's horizontal back gesture.
        let enabled = matches!(self.page, Page::Terminal(id) if self.keybar_reveal(id) >= 1. && self.session_connected(id))
            && !transitioning && !drawer_visible && self.modal.is_none() && !DropdownState::has_open(cx);
        if !enabled { self.cancel_contacts(cx); }
        let amount = self.keybar_motion.items.iter().map(|item| item.amount()).fold(0., f32::max);
        if amount > 0. && !self.keybar.rows.is_empty() {
            let edge = keyboard_edge.unwrap_or(bottom);
            let height = keybar_height(window, &self.keybar, edge);
            let mut bar = controls::Keybar::preview(self.keybar.clone());
            if enabled { bar = bar.interactive(self.contacts.clone(), &self.chord); }
            main_screen = main_screen.child(
                div().absolute().left(px(left)).right(px(right)).bottom(px(edge)).h(px(height))
                    .child(self.key_reveal.layer(bar, amount, height)),
            );
        }
        self.floating_motion.update(floating_action.filter(|_| !drawer_visible), window, cx);
        let floating_layers = self.floating_motion.items.iter().filter_map(|item| {
            let action_opacity = item.amount();
            if action_opacity == 0. {
                return None;
            }
            let ui = ui.with_floating_scale(paxri_ui::components::OverlayMotion::scale(action_opacity));
            let button = match &item.control {
                FloatingAction::Pair => Self::pairing_actions(ui, window, cx),
                FloatingAction::NewTerminal(peer) => {
                    let target = peer.clone();
                    devices::new_session_button(ui)
                        .on_click(cx.listener(move |this, _, w, cx| this.open(target.clone(), None, w, cx)))
                        .into_any_element()
                }
                FloatingAction::Sessions(targets) => directory::session_launcher(ui, targets.clone(),
                    cx.listener(|this, id: &String, w, cx| this.open(id.clone(), None, w, cx)))?,
                FloatingAction::LatestLog => network::go_to_latest_button(ui).on_click(cx.listener(|this, _, _, cx| {
                    this.network_page.apply(network::NetworkAction::Latest);
                    cx.notify();
                })).into_any_element(),
                FloatingAction::AddForward => ui.floating_action("add-forward", Icon::Plus, "Add forwarding rule")
                    .on_click(cx.listener(|this, _, _, cx| this.open_rule(None, cx))).into_any_element(),
            };
            let layer = div().id(("floating-action-layer", item.id))
                .absolute().top(px(top)).bottom(px(bottom)).left(px(left)).right(px(right))
                .child(floating_corner().opacity(action_opacity).child(button)
                    .when(transitioning || drawer_visible || action_opacity < 1., |corner| {
                        corner.child(div().absolute().inset_0().occlude())
                    }));
            Some(layer)
        }).collect::<Vec<_>>();
        let main_screen = main_screen.when(drawer_visible, |screen| {
            screen.child(self.navigation_scrim(drawer, ui, cx))
        });
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .when(drawer_visible, |root| root.bg(rgb(ui.colors.card)))
            .font(self.ui_font.clone())
            .text_color(rgb(ui.colors.canvas.foreground))
            .child(self.drawer_gesture_layer(drawer_width, viewport_width, cx))
            .when(drawer_visible && shift > 0., |root| {
                root.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(shift))
                        .overflow_hidden()
                        .child(self.navigation_drawer(
                            drawer,
                            drawer_width,
                            [left, top, right, bottom],
                            ui,
                            cx,
                        )),
                )
            })
            .child(main_screen)
            .children(floating_layers)
            .children(modal_progress.and_then(|progress| self.modal_overlay(ui, progress, cx))
                .map(|modal| deferred(modal).priority(2)))
            .children(Toast::overlay(window, cx).map(|toast| deferred(toast).priority(3)))
    }
}
