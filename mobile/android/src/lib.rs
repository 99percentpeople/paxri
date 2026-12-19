mod bridge;
mod client;
mod fonts;
mod forwards;
mod gateway;
mod keybar;
mod navigation;
mod network;
mod profile;
mod sessions;
mod settings;
mod termux;
mod touch;
mod views;

use alacritty_terminal::term::TermMode;
use android_activity::AndroidApp;
use anyhow::Result;
use async_channel::Sender;
use bridge::*;
use client::{Client, Peers, Presence};
use gateway::{GATEWAY, GatewayPolicy, GatewayStatus};
use gpui::{prelude::*, *};
use navigation::{ControlMotion, Drawer, RouteKind, Router};
use paxri_control::LOCAL_TERMINAL;
use paxri_config::keybar::KeybarSettings;
use paxri_config::shortcuts::{TerminalAction, TerminalControls};
use paxri_terminal::managed::{Key as SessionKey, Request as TerminalRequest};
use paxri_terminal::{Frame, Size as PtySize};
use paxri_pages::{
    connections::{DIRECTORY_REFRESH_TICKS, PEER_SAMPLE_INTERVAL, STATUS_REFRESH_TICKS},
    directory::{DeviceFilters, SessionFilters, SessionListRequest},
    forwarding::ForwardFilters,
    platform_permissions::{PlatformPermissions, TermuxState},
    sessions::title::TabTitle,
};
use paxri_ui::{
    components::{ActiveDropdown, DropdownState, Toast, Ui},
    terminal::{
        cursor::Preedit,
        emulator::{Emulator, GridSize},
        keybar as controls, keys,
    },
    theme::{
        self,
        fonts::{CellSize, TerminalFont},
    },
};
use sessions::{
    AttachmentId, LifecycleEvent, PeerConnectionState, PeerLifecycle, Session, SessionAction,
    SessionState, StreamEnd,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, atomic::Ordering};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use views::initial_size;

struct PendingPairing {
    peer_id: String,
    cancel: Option<oneshot::Sender<()>>,
}

enum Update {
    GatewayStatus(GatewayStatus),
    GatewayStopped,
    Ready(Arc<Client>, Peers),
    Error(String),
    Devices(Peers),
    Paired(Result<Option<Peers>, String>),
    PairCode(String),
    Composing {
        id: u64,
        text: String,
        selection: std::ops::Range<usize>,
    },
    HardwareText(u64, String),
    Shortcut(u64, Keystroke, Option<TerminalAction>),
    Key {
        id: u64,
        value: String,
        named: bool,
    },
    CancelContacts,
    Flushed(u64, i64),
    DisplayChanged,
    DeviceNameChanged,
    Gesture(u64, touch::Gesture),
    Close,
    BackStarted,
    BackProgressed(f32),
    BackCancelled,
    PlatformPermissions { unrestricted: bool, resumed: bool },
    TermuxStateChanged(TermuxState),
    TermuxCheck { id: i64, status: i32 },
    TermuxAccess { select: bool, granted: bool },
    Resumed,
    NetworkRefreshed,
    HostConfirmed(AttachmentId),
    Connected(AttachmentId),
    RetrySession(String, u64),
    History(AttachmentId, Box<Emulator>),
    Output(AttachmentId, Vec<u8>),
    Hosted(String, u64, Option<Vec<SessionKey>>),
    EndedHosted(String, SessionKey, Result<(), String>),
    Presence(Presence),
    Reconnected {
        id: String,
        name: String,
        result: Result<(Vec<paxri_core::connection::PeerConnection>, PeerConnectionState), String>,
    },
    ForwardChanged {
        selected: String,
        invalidated: Vec<String>,
        result: Result<(), String>,
    },
    ForwardRules(
        String,
        u64,
        Result<paxri_control::forwarding::Rules, String>,
    ),
    End(AttachmentId, Result<u32>),
    SessionGone(AttachmentId),
}

#[derive(Clone, PartialEq)]
enum Page {
    Devices,
    Network,
    Sessions(Option<String>),
    Settings,
    Forwards(Option<String>),
    ForwardEdit {
        owner: Option<String>,
        scope: Option<String>,
    },
    SettingsCategory(paxri_pages::settings::SettingsSection),
    TermuxGuide { select: bool },
    Peer(String),
    Terminal(u64),
}

enum Modal {
    InstallUpdate(Arc<paxri_pages::settings::updates::Download>),
    ResetAppSettings,
    DeleteShellProfile(paxri_config::shell::ShellProfile),
    Unpair {
        id: String,
        generation: Option<String>,
        name: String,
    },
    RemoveForward {
        owner: String,
        name: String,
        route: String,
    },
    PairCode {
        input: Entity<paxri_ui::components::input::Input>,
    },
    RenameSession {
        peer: String,
        key: SessionKey,
        input: Entity<paxri_ui::components::input::Input>,
    },
    OpenLink {
        uri: String,
    },
}

struct Mobile {
    app_updates: paxri_pages::settings::updates::Updates,
    android: AndroidApp,
    window: AnyWindowHandle,
    ui_font: Font,
    terminal_zoom: f32,
    font: TerminalFont,
    selection_handles: Option<(u64, [i32; 5], bool)>,
    touch_area: Option<touch::TouchArea>,
    keyboard_on_entry: Option<u64>,
    rt: Handle,
    client: Option<Arc<Client>>,
    updates: Sender<Update>,
    peers: Peers,
    presence: Presence,
    lifecycles: BTreeMap<String, PeerLifecycle>,
    forwards: forwards::ForwardList,
    rule_form: forwards::RuleForm,
    sessions: BTreeMap<u64, Session>,
    session_names: paxri_pages::sessions::title::SessionTitles,
    ending_hosted: BTreeSet<(String, SessionKey)>,
    reconnecting: BTreeSet<String>,
    last_session_number: BTreeMap<String, usize>,
    hosted: BTreeMap<String, Vec<SessionKey>>,
    // Each in-flight list tracks sessions that ended after the request started.
    listing_peers: BTreeMap<String, SessionListRequest<Vec<SessionKey>>>,
    session_list_errors: BTreeSet<String>,
    forward_filters: ForwardFilters,
    device_filters: DeviceFilters,
    session_filters: SessionFilters,
    terminal_return: Page,
    page: Page,
    route: Router,
    keybar_motion: ControlMotion<u64>,
    key_reveal: controls::Reveal,
    contacts: Entity<controls::Contacts>,
    chord: controls::Chord,
    pending_keys: BTreeMap<i64, controls::Action>,
    next_key: i64,
    floating_motion: ControlMotion<views::FloatingAction>,
    drawer: Drawer,
    network_search: paxri_pages::network::NetworkSearch,
    network_drag: Option<navigation::NetworkDrag>,
    detail_return_peer: Option<String>,
    connection_history: paxri_pages::connections::ConnectionHistory,
    network_page: paxri_pages::network::NetworkPage,
    modal: Option<Modal>,
    modal_motion: paxri_ui::components::OverlayMotion,
    name_input: Entity<paxri_ui::components::input::Input>,
    node_editors: paxri_pages::settings::relays::NodeEditors,
    saved_native: paxri_config::Native,
    permissions: paxri_config::permissions::Policy,
    gateway_status: GatewayStatus,
    gateway_policy: GatewayPolicy,
    gateway_details: paxri_ui::components::Disclosure,
    data_dir: Option<std::path::PathBuf>,
    keybar: Arc<KeybarSettings>,
    key_editor: Option<keybar::Editor>,
    terminal_settings: paxri_pages::settings::terminal::TerminalSettings,
    shell_form: Option<Entity<paxri_pages::settings::terminal::ShellForm>>,
    drawer_scroll: ScrollHandle,
    settings_scroll: ScrollHandle,
    bottom_inset: f32,
    dark_system_bar_icons: Option<bool>,
    editing_input: Option<Entity<paxri_ui::components::input::Input>>,
    generation: u64,
    pairing: Option<PendingPairing>,
}

impl Mobile {
    fn apply_zoom(&mut self, zoom: theme::Zoom, save: bool, cx: &mut Context<Self>) {
        let scale = zoom.scale(self.terminal_zoom);
        if self.terminal_zoom != scale {
            self.terminal_zoom = scale;
            self.update_session_fonts();
            cx.notify();
        }
        if save && let Err(error) = settings::config_path(self.data_dir.as_deref()).and_then(|path| {
            paxri_config::file::set_gui(&path, paxri_config::gui::GuiChange::Zoom((scale != 1.).then_some(scale)), true)
        })
        {
            log::warn!("Saving terminal zoom: {error}");
        }
    }

    fn update_session_fonts(&mut self) {
        let font = self.font.clone().scaled(self.terminal_zoom);
        for session in self.sessions.values_mut() {
            session.screen.font = font.clone();
        }
    }

    fn bind_terminal_shortcuts(cx: &mut Context<Self>) {
        let mobile = cx.weak_entity();
        let subscription = cx.intercept_keystrokes(move |event, window, cx| {
            let action = keys::local_action(&event.keystroke, theme::terminal_controls(cx));
            if action.is_some() || event.keystroke.modifiers.control {
                let _ = mobile.update(cx, |view, cx| {
                    if let Page::Terminal(id) = view.page
                        && !view.drawer.open
                        && view.modal.is_none()
                        && !DropdownState::has_open(cx)
                        && view.terminal_shortcut(id, &event.keystroke, action, cx)
                    {
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                });
            }
        });
        cx.on_release(move |_, _| drop(subscription)).detach();
    }

    fn terminal_shortcut(
        &mut self,
        id: u64,
        key: &Keystroke,
        action: Option<TerminalAction>,
        cx: &mut Context<Self>,
    ) -> bool {
        let connected = self.session_connected(id);
        let Some(s) = self.sessions.get_mut(&id) else {
            return false;
        };
        match keys::terminal_input(key, action, &s.screen) {
            Some(keys::TerminalInput::Copy(text)) => {
                if let Err(error) = gpui_mobile::packages::clipboard::set_text(&text) {
                    Toast::show(error, self.window, cx);
                }
            }
            Some(keys::TerminalInput::Zoom(zoom)) => self.apply_zoom(zoom, true, cx),
            Some(keys::TerminalInput::Paste) => self.handle_gesture(id, touch::Gesture::Paste, cx),
            Some(keys::TerminalInput::Send(bytes)) if connected => {
                s.screen.term.selection = None;
                s.write_input(bytes);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    fn bind_input(
        input: &Entity<paxri_ui::components::input::Input>,
        keyboard: gpui_mobile::KeyboardType,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe(
            input,
            |this: &mut Mobile,
             field,
             _: &paxri_ui::components::input::EditingFinished,
             cx| {
                if this.editing_input.as_ref() != Some(&field) {
                    return;
                }
                if field == this.name_input {
                    this.commit_device_name(cx);
                }
                this.editing_input = None;
                gpui_mobile::set_text_input_callback(None);
                gpui_mobile::hide_keyboard();
                cx.notify();
            },
        )
        .detach();
        cx.subscribe(
            input,
            move |this: &mut Mobile,
                  field,
                  _: &paxri_ui::components::input::KeyboardRequested,
                  cx| {
                this.editing_input = Some(field.clone());
                let field = field.downgrade();
                let mut app = cx.to_async();
                gpui_mobile::set_text_input_callback(Some(Box::new(move |text| {
                    let _ = field.update(&mut app, |input, cx| {
                        input.insert_hardware_text(text, cx)
                    });
                })));
                gpui_mobile::show_keyboard_with_type(keyboard);
            },
        )
        .detach();
    }

    fn short_peer_id(&self, id: &str) -> String {
        let peers: BTreeMap<_, _> = self.peers.keys().map(|k| (k.clone(), k.clone())).collect();
        paxri_config::peer_id::short_ids(&peers)
            .remove(id)
            .unwrap_or_else(|| paxri_config::peer_id::default_prefix(id).to_owned())
    }

    fn open_modal(&mut self, modal: Modal, cx: &mut Context<Self>) {
        DropdownState::dismiss_active(cx);
        self.drawer.set_open(false);
        if matches!(self.page, Page::Terminal(_)) {
            self.set_touch_area(0, [0; 4], false);
        }
        self.modal_motion.set_open(true, cx);
        self.modal = Some(modal);
        self.sync_back(cx);
        cx.notify();
    }

    fn can_open_drawer(&self, cx: &App) -> bool {
        self.modal.is_none()
            && !DropdownState::has_open(cx)
            && !self.route.is_active()
            && matches!(
                self.page,
                Page::Devices | Page::Sessions(None) | Page::Forwards(None) | Page::Settings
            )
    }

    fn can_swipe_back(&self, cx: &App) -> bool {
        self.modal.is_none()
            && !DropdownState::has_open(cx)
            && !matches!(
                self.page,
                Page::Devices
                    | Page::Network
                    | Page::Sessions(None)
                    | Page::Forwards(None)
                    | Page::Settings
                    | Page::Terminal(_)
            )
    }

    fn can_render_page(&self, page: &Page) -> bool {
        match page {
            Page::Peer(id) => self.peers.contains_key(id),
            Page::Terminal(id) => self.sessions.contains_key(id),
            Page::SettingsCategory(keybar::SECTION) => self.key_editor.is_some(),
            Page::SettingsCategory(paxri_pages::settings::catalog::SHELL_EDITOR) => self.shell_form.is_some(),
            _ => true,
        }
    }

    fn back_target(&self) -> Option<Page> {
        let target = match self.page {
            Page::Devices => return None,
            Page::TermuxGuide { .. }
            | Page::SettingsCategory(keybar::SECTION | paxri_pages::settings::catalog::SHORTCUTS | paxri_pages::settings::catalog::SHELL_EDITOR) => {
                Page::SettingsCategory(paxri_pages::settings::catalog::TERMINAL)
            }
            Page::SettingsCategory(paxri_pages::settings::catalog::PERMISSIONS) => self.detail_return_peer
                .as_ref().filter(|id| self.peers.contains_key(*id))
                .map_or(Page::Settings, |id| Page::Peer(id.clone())),
            Page::SettingsCategory(_) => Page::Settings,
            Page::ForwardEdit { ref scope, .. } => Page::Forwards(scope.clone()),
            Page::Forwards(Some(ref id)) => Page::Peer(id.clone()),
            Page::Sessions(Some(ref peer)) => Page::Peer(peer.clone()),
            Page::Network => self.detail_return_peer.as_ref().filter(|id| self.peers.contains_key(*id))
                .map_or(Page::Devices, |id| Page::Peer(id.clone())),
            Page::Terminal(_) => self.terminal_return.clone(),
            _ => Page::Devices,
        };
        Some(target)
    }

    fn dismiss_keyboard(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(input) = self.editing_input.take() {
            if self.name_input == input {
                self.commit_device_name(cx);
            } else if let Some(field) = self
                .terminal_settings
                .numbers
                .iter()
                .find(|f| f.read(cx).input == input)
            {
                field.update(cx, |field, cx| field.commit(cx));
            }
            gpui_mobile::set_text_input_callback(None);
            gpui_mobile::hide_keyboard();
            if let Some(window) = window {
                window.blur(cx);
            }
        }
    }

    fn dismiss_modal(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if !self.modal_motion.is_open() { return; }
        self.modal_motion.set_open(false, cx);
        let Some(modal) = self.modal.as_ref() else {
            return;
        };
        if let Modal::PairCode { input } | Modal::RenameSession { input, .. } = modal {
            if self.editing_input.as_ref() == Some(input) {
                self.editing_input = None;
                gpui_mobile::set_text_input_callback(None);
                gpui_mobile::hide_keyboard();
            }
            if let Some(window) = window {
                window.blur(cx);
            }
        }
        if let Page::Terminal(id) = self.page
            && self.session_connected(id)
            && let Some(s) = self.sessions.get(&id)
        {
            Self::start_input(s);
        }
        self.sync_back(cx);
        cx.notify();
    }

    fn confirm_unpair(
        &mut self,
        id: String,
        generation: Option<String>,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.open_modal(
            Modal::Unpair {
                id,
                generation,
                name,
            },
            cx,
        );
    }

    fn confirm_remove_forward(
        &mut self,
        owner: String,
        name: String,
        route: String,
        cx: &mut Context<Self>,
    ) {
        self.open_modal(Modal::RemoveForward { owner, name, route }, cx);
    }

    fn open_link_modal(&mut self, uri: String, cx: &mut Context<Self>) {
        self.open_modal(Modal::OpenLink { uri }, cx);
    }

    fn open_pair_code_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = paxri_ui::components::input::Input::setting("Paste pairing code", cx);
        Self::bind_input(&input, gpui_mobile::KeyboardType::Default, cx);
        let focus_input = input.clone();
        self.open_modal(Modal::PairCode { input }, cx);
        window.on_next_frame(move |w, cx| {
            focus_input.update(cx, |field, cx| field.edit_at_end(w, cx));
        });
    }

    fn open_rename_session_modal(
        &mut self,
        peer: String,
        key: SessionKey,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = paxri_ui::components::input::Input::setting("Use terminal title", cx);
        input.update(cx, |field, cx| field.set_text(&current, cx));
        Self::bind_input(&input, gpui_mobile::KeyboardType::Default, cx);
        let focus_input = input.clone();
        self.open_modal(Modal::RenameSession { peer, key, input }, cx);
        window.on_next_frame(move |w, cx| {
            focus_input.update(cx, |field, cx| field.edit_at_end(w, cx));
        });
    }

    fn reconnect_device(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if !self.reconnecting.insert(id.clone()) {
            return;
        }
        Toast::show(format!("Reconnecting to {name}…"), self.window, cx);
        let updates = self.updates.clone();
        self.rt.spawn(async move {
            let result = client.reconnect(&id).await.map_err(|e| format!("{e:#}"));
            let _ = updates.send(Update::Reconnected { id, name, result }).await;
        });
    }

    fn unpair_device(
        &mut self,
        id: String,
        generation: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let updates = self.updates.clone();
        self.rt.spawn(async move {
            let event = match client.unpair(&id, generation.as_deref()).await {
                Ok(peers) => Update::Devices(peers),
                Err(err) => Update::Error(format!("Unpairing device: {err:#}")),
            };
            let _ = updates.send(event).await;
        });
        cx.notify();
    }

    fn submit_pair_code(&mut self, code: String, cx: &mut Context<Self>) -> bool {
        let Some(client) = self.client.clone() else {
            return false;
        };
        if self.pairing.is_some() {
            return false;
        }
        let invite = match paxri_native::gateway::pairing::Invitation::parse(&code) {
            Ok(invite) => invite,
            Err(error) => {
                Toast::show(error.to_string(), self.window, cx);
                return false;
            }
        };
        let (cancel, canceled) = oneshot::channel();
        self.pairing = Some(PendingPairing {
            peer_id: invite.ticket.endpoint_addr().id.to_string(),
            cancel: Some(cancel),
        });
        self.navigate(Page::Devices, cx);
        let tx = self.updates.clone();
        self.rt.spawn(async move {
            let outcome = client.pair(invite, canceled).await;
            let _ = tx
                .send(Update::Paired(outcome.map_err(|e| format!("{e:#}"))))
                .await;
        });
        true
    }

    fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        self.navigate_with(page, false, None, cx);
    }

    fn commit_swipe_back(
        &mut self,
        target: Page,
        velocity: f32,
        width: f32,
        cx: &mut Context<Self>,
    ) {
        self.navigate_with(target, true, Some((velocity, width)), cx);
    }

    fn navigate_with(
        &mut self,
        page: Page,
        explicit_back: bool,
        swipe_handoff: Option<(f32, f32)>,
        cx: &mut Context<Self>,
    ) {
        let previous = self.page.clone();
        if self.page != page {
            self.modal = None;
            self.modal_motion = Default::default();
        }
        if let Page::Forwards(scope) = &page
            && !matches!(self.page, Page::ForwardEdit { .. })
        {
            self.forward_filters.for_device(scope.clone(), cx);
        }
        if self.page != page {
            self.dismiss_keyboard(None, cx);
        }
        if self.page == Page::SettingsCategory(keybar::SECTION) && self.page != page {
            self.finish_keybar_fields(None, cx);
        }
        if let Page::Terminal(id) = self.page {
            self.set_touch_area(0, [0; 4], false);
            self.cancel_contacts(cx);
            gpui_mobile::set_text_input_callback(None);
            gpui_mobile::hide_keyboard();
            if let Some(session) = self.sessions.get_mut(&id) {
                let release = session.touch_mouse.end(*session.screen.term.mode());
                if !release.is_empty() {
                    let _ = session.input.send(Frame::Data(release));
                }
                session.composing.clear();
                session.screen.term.selection = None;
            }
        }
        let focused_session = if let Page::Terminal(id) = &page
            && let Some(session) = self.sessions.get(id)
        {
            Some((
                session.peer.clone(),
                *id,
                self.page != page
                    && session.job.is_some()
                    && session.attempt_started_at.elapsed() >= client::SLOW_ATTACH_PROBE_DELAY,
            ))
        } else {
            None
        };
        if matches!(page, Page::Terminal(_)) && !matches!(self.page, Page::Terminal(_)) {
            self.terminal_return = self.page.clone();
        }
        if self.page != page {
            if self.page == Page::Network {
                self.network_drag = None;
                self.network_page.finish_motion();
            }
            self.detail_return_peer = match (&self.page, &page) {
                (Page::Peer(id), Page::Network | Page::SettingsCategory(paxri_pages::settings::catalog::PERMISSIONS)) => Some(id.clone()),
                _ => None,
            };
            self.keyboard_on_entry = match page {
                Page::Terminal(id) => {
                    self.key_reveal = controls::Reveal::default();
                    Some(id)
                }
                _ => None,
            };
            DropdownState::dismiss_active(cx);
            self.settings_scroll.set_offset(Point::default());
            if let Some((velocity, width)) = swipe_handoff {
                self.route.commit_back_drag(previous, &page, velocity, width);
            } else {
                self.route.transition(previous, &page, explicit_back);
            }
        }
        self.page = page;
        self.remember_terminal();
        if self.page != Page::SettingsCategory(keybar::SECTION)
            && !self.route.references(&Page::SettingsCategory(keybar::SECTION))
        {
            self.key_editor = None;
        }
        let shell_page = Page::SettingsCategory(paxri_pages::settings::catalog::SHELL_EDITOR);
        if self.page != shell_page && !self.route.references(&shell_page) {
            self.shell_form = None;
        }
        if let Some((peer, id, stalled)) = focused_session {
            self.emit_lifecycle(&peer, LifecycleEvent::SessionFocused { id, stalled }, cx);
        }
        self.watch_current_page();
        self.dispatch_all_pending(cx);
        self.refresh_sessions();
        self.sync_forwards(false);
        self.drawer.set_open(false);
        self.sync_back(cx);
    }

    fn watch_current_page(&self) {
        if let Some(client) = &self.client {
            client.watch_peer(
                match &self.page {
                    Page::Peer(id) => Some(id.as_str()),
                    Page::Terminal(id) => self.sessions.get(id).map(|s| s.peer.as_str()).filter(|p| *p != LOCAL_TERMINAL),
                    _ => None,
                },
                match self.page {
                    Page::Sessions(_) | Page::Network =>
                        Some(PEER_SAMPLE_INTERVAL * STATUS_REFRESH_TICKS),
                    Page::Devices | Page::Forwards(_) => Some(PEER_SAMPLE_INTERVAL * DIRECTORY_REFRESH_TICKS),
                    _ => None,
                },
                self.page == Page::Network,
            );
        }
    }

    fn sync_back(&self, cx: &App) {
        let enabled = self.drawer.open
            || self.drawer.is_dragging()
            || self.modal.is_some()
            || self.page != Page::Devices
            || DropdownState::has_open(cx);
        if CAN_GO_BACK.swap(enabled, Ordering::AcqRel) != enabled
            && let Err(error) = activity_action(&self.android, ActivityAction::BackEnabled(enabled))
        {
            log::warn!("Updating Android back navigation: {error}");
        }
    }

    fn back(&mut self, cx: &mut Context<Self>) {
        if self.drawer.open || self.drawer.is_dragging() || self.drawer.is_predictive() {
            self.drawer.set_open(false);
            self.sync_back(cx);
            return;
        }
        let page = self.back_target().unwrap_or(Page::Devices);
        self.navigate_with(page, true, None, cx);
    }

    fn confirm_terminal_output(&mut self, attachment: AttachmentId, cx: &mut Context<Self>) {
        let AttachmentId { session: id, generation } = attachment;
        if self.session_state(id).is_some_and(SessionState::is_initializing)
            && let Some(peer) = self.sessions.get(&id).map(|s| s.peer.clone())
        {
            self.emit_lifecycle(&peer, LifecycleEvent::HostConfirmed { id, generation }, cx);
        }
    }

    fn refresh_terminal_title(&mut self, id: u64, cx: &mut Context<Self>) -> bool {
        if let Some(session) = self.sessions.get(&id)
            && let Some(title) = session.screen.take_title_update()
            && session.title.update(cx, |tab, _| tab.set_pty(title))
        {
            self.assign_terminal_defaults(cx);
            return true;
        }
        false
    }

    fn update(&mut self, event: Update, cx: &mut Context<Self>) {
        if let Update::HostConfirmed(id)
        | Update::Connected(id)
        | Update::History(id, _)
        | Update::Output(id, _)
        | Update::End(id, _)
        | Update::SessionGone(id) = &event
            && !self.session_generation_matches(*id)
        {
            return;
        }
        let devices_changed = matches!(
            &event,
            Update::Presence(_) | Update::Ready(..) | Update::Devices(_) | Update::Paired(_)
        );
        match event {
            Update::GatewayStatus(status) => {
                self.gateway_status = status;
                self.sync_relay_editor(cx);
            }
            Update::GatewayStopped => {
                self.client = None;
                self.presence = Presence::default();
                self.sync_relay_editor(cx);
                self.hosted.clear();
                self.reconnecting.clear();
                self.listing_peers.clear();
                self.session_list_errors.clear();
                let peer_ids: Vec<String> = self.lifecycles.keys().cloned().collect();
                for peer in peer_ids {
                    self.emit_lifecycle(
                        &peer,
                        LifecycleEvent::ConnectionChanged(PeerConnectionState::Disconnected),
                        cx,
                    );
                }
                self.sync_forwards(false);
            }
            Update::Ready(client, peers) => {
                self.network_page.receive([], true);
                client.notify_ui_attached();
                self.permissions = client.policy();
                self.client = Some(client);
                self.emit_lifecycle(LOCAL_TERMINAL, LifecycleEvent::ConnectionChanged(
                    PeerConnectionState::Connected { connection_id: 1 },
                ), cx);
                self.sync_relay_editor(cx);
                self.peers = peers;
                self.watch_current_page();
                self.refresh_sessions();
                if let Err(error) = activity_action(&self.android, ActivityAction::PairingReady) {
                    Toast::show(error, self.window, cx);
                }
            }
            Update::Error(error) => {
                Toast::show(error, self.window, cx);
            }
            Update::PairCode(code) => {
                self.submit_pair_code(code, cx);
            }
            Update::Paired(result) => {
                self.pairing = None;
                match result {
                    Ok(Some(peers)) => {
                        self.peers = peers;
                        Toast::show("Device paired", self.window, cx);
                    }
                    Ok(None) => Toast::show("Pairing canceled", self.window, cx),
                    Err(error) => Toast::show(error, self.window, cx),
                }
            }
            Update::Devices(peers) => {
                let revoked = match &mut self.page {
                    Page::Peer(id) | Page::Sessions(Some(id)) | Page::Forwards(Some(id)) => {
                        !peers.contains_key(id)
                    }
                    Page::ForwardEdit { owner, scope } => {
                        if scope.as_ref().is_some_and(|id| !peers.contains_key(id)) {
                            *scope = None;
                        }
                        if owner.as_ref().is_some_and(|id| !peers.contains_key(id)) {
                            *owner = self
                                .rule_form
                                .original_owner
                                .clone()
                                .filter(|id| peers.contains_key(id));
                        }
                        self.rule_form
                            .original_owner
                            .as_ref()
                            .is_some_and(|id| !peers.contains_key(id))
                    }
                    Page::Terminal(id) => self
                        .sessions
                        .get(id)
                        .is_some_and(|s| s.peer != LOCAL_TERMINAL && !peers.contains_key(&s.peer)),
                    Page::Devices
                    | Page::Network
                    | Page::Settings
                    | Page::SettingsCategory(_)
                    | Page::TermuxGuide { .. }
                    | Page::Sessions(None)
                    | Page::Forwards(None) => false,
                };
                if revoked {
                    self.navigate(Page::Devices, cx);
                }
                let removed_peers: Vec<String> = self
                    .peers
                    .keys()
                    .filter(|p| !peers.contains_key(*p))
                    .cloned()
                    .collect();
                if !removed_peers.is_empty() {
                    Toast::show("Device unpaired", self.window, cx);
                }
                for removed in &removed_peers {
                    self.listing_peers.remove(removed);
                    self.emit_lifecycle(removed, LifecycleEvent::PeerRemoved, cx);
                    self.lifecycles.remove(removed);
                    if let Err(e) = self.session_names.retain(removed, |_| false) {
                        log::warn!("Removing session titles: {e}");
                    }
                }
                self.sessions.retain(|_, s| s.peer == LOCAL_TERMINAL || peers.contains_key(&s.peer));
                self.hosted.retain(|peer, _| peer == LOCAL_TERMINAL || peers.contains_key(peer));
                self.session_list_errors
                    .retain(|peer| peer == LOCAL_TERMINAL || peers.contains_key(peer));
                if self
                    .forward_filters
                    .scope
                    .device
                    .as_ref()
                    .is_some_and(|id| !peers.contains_key(id))
                {
                    self.forward_filters.scope.device = None;
                }
                if self
                    .session_filters
                    .scope
                    .device
                    .as_ref()
                    .is_some_and(|id| id != LOCAL_TERMINAL && !peers.contains_key(id))
                {
                    self.session_filters.scope.device = None;
                }
                if matches!(&self.terminal_return, Page::Sessions(Some(id)) | Page::Peer(id) if !peers.contains_key(id))
                {
                    self.terminal_return = Page::Sessions(None);
                }
                self.last_session_number
                    .retain(|peer, _| peer == LOCAL_TERMINAL || peers.contains_key(peer));
                self.permissions.devices.retain(|id, _| peers.contains_key(id));
                self.peers = peers;
                let mut names_changed = false;
                for s in self.sessions.values_mut() {
                    if let Some(peer) = self.peers.get(&s.peer)
                        && s.name.as_ref() != peer.name.as_str()
                    {
                        s.name = peer.name.clone().into();
                        s.title.update(cx, |title, cx| {
                            if title.clear_fallback() {
                                cx.notify();
                            }
                        });
                        names_changed = true;
                    }
                }
                if names_changed {
                    self.assign_terminal_defaults(cx);
                }
            }
            Update::DisplayChanged => {}
            Update::DeviceNameChanged => {
                let names = DEVICE_NAME.borrow().clone();
                self.name_input
                    .update(cx, |input, cx| input.set_placeholder(&names.system, cx));
            }
            Update::Gesture(id, gesture) => self.handle_gesture(id, gesture, cx),
            Update::Composing {
                id,
                text,
                selection,
            } => {
                if self.page == Page::Terminal(id)
                    && self.session_connected(id)
                    && let Some(s) = self.sessions.get_mut(&id)
                {
                    s.composing.replace(None, &text, Some(selection));
                }
            }
            Update::Close => {
                if DropdownState::back_active(cx) {
                    return;
                }
                if self.modal.is_some() {
                    self.dismiss_modal(None, cx);
                    return;
                }
                self.back(cx);
            }
            Update::BackStarted => {
                if DropdownState::has_open(cx) || self.modal.is_some() {
                    return;
                }
                if self.drawer.begin_predictive_back() {
                    cx.notify();
                    return;
                }
                if self.page == Page::Network {
                    self.network_drag = None;
                    self.network_page.finish_motion();
                }
                if let Some(target) = self.back_target() {
                    self.route.begin_predictive_back(target);
                }
            }
            Update::BackProgressed(progress) => {
                if self.drawer.is_predictive() {
                    if !self.drawer.update_predictive_back(progress) {
                        return;
                    }
                } else if self.route.is_predictive() {
                    if !self.route.update_predictive_back(progress) {
                        return;
                    }
                } else {
                    return;
                }
            }
            Update::BackCancelled => {
                let changed = self.drawer.cancel_predictive_back()
                    | self.route.cancel_predictive_back();
                if !changed {
                    return;
                }
            }
            Update::Shortcut(id, key, action) => {
                if self.page == Page::Terminal(id)
                    && !self.drawer.open
                    && self.modal.is_none()
                    && !DropdownState::has_open(cx)
                {
                    self.terminal_shortcut(id, &key, action, cx);
                }
            }
            Update::HardwareText(id, value) => {
                if self.page == Page::Terminal(id) {
                    let _ =
                        activity_action(&self.android, ActivityAction::HardwareText(id, &value));
                }
            }
            Update::CancelContacts => self.cancel_contacts(cx),
            Update::Flushed(id, token) => {
                if let Some(action) = self.pending_keys.remove(&token)
                    && self.page == Page::Terminal(id) && self.session_connected(id)
                    && let Some(s) = self.sessions.get_mut(&id)
                    && let Some(bytes) = self.chord.apply(&action, s.screen.term.mode().contains(TermMode::APP_CURSOR))
                {
                    s.write_input(bytes);
                }
            }
            Update::Key { id, value, named } => {
                if self.page == Page::Terminal(id) && self.session_connected(id)
                    && let Some(s) = self.sessions.get_mut(&id)
                    && let Some(bytes) = self.chord.input(&value, named, s.screen.term.mode().contains(TermMode::APP_CURSOR))
                {
                    s.write_input(bytes);
                }
            }
            Update::TermuxStateChanged(state) => {
                if cx.global::<PlatformPermissions>().termux != state {
                    refresh_termux(&self.android, state, cx);
                }
            }
            Update::TermuxCheck { id, status } => {
                cx.global_mut::<PlatformPermissions>().complete_termux(id, status);
            }
            Update::TermuxAccess { select, granted } => {
                if !granted {
                    Toast::show("Allow Termux commands in Android settings for Paxri.", self.window, cx);
                } else if select {
                    self.change_gateway(paxri_config::startup::GatewayChange::Shell(
                        paxri_config::shell::Shell::Termux,
                    ), cx);
                }
            }
            Update::PlatformPermissions { unrestricted, resumed } => {
                if cx.global::<PlatformPermissions>().battery_unrestricted != unrestricted {
                    cx.global_mut::<PlatformPermissions>().battery_unrestricted = unrestricted;
                }
                if resumed {
                    refresh_termux(&self.android, termux_state(), cx);
                }
            }
            Update::Resumed => {
                let away = take_background_duration();
                let should_refresh = away.is_none_or(|elapsed| elapsed >= std::time::Duration::from_secs(2))
                    || self.sessions.values().any(|s| !self.peer_connection(&s.peer).is_connected());
                if should_refresh && let Some(client) = self.client.clone() {
                    let updates = self.updates.clone();
                    self.rt.spawn(async move {
                        client.refresh_network().await;
                        let _ = updates.send(Update::NetworkRefreshed).await;
                    });
                } else {
                    self.dispatch_all_pending(cx);
                }
            }
            Update::NetworkRefreshed => {
                let peers: Vec<String> = self.lifecycles.keys().cloned().collect();
                for peer in peers {
                    self.emit_lifecycle(&peer, LifecycleEvent::NetworkRefreshed, cx);
                }
                self.dispatch_all_pending(cx);
                self.refresh_sessions();
            }
            Update::HostConfirmed(AttachmentId {
                session: id,
                generation,
            }) => {
                if let Some(peer) = self.sessions.get(&id).map(|s| s.peer.clone()) {
                    self.emit_lifecycle(
                        &peer,
                        LifecycleEvent::HostConfirmed { id, generation },
                        cx,
                    );
                }
            }
            Update::Connected(AttachmentId {
                session: id,
                generation,
            }) => {
                if let Some(peer) = self.sessions.get(&id).map(|s| s.peer.clone()) {
                    self.emit_lifecycle(
                        &peer,
                        LifecycleEvent::SessionConnected { id, generation },
                        cx,
                    );
                }
            }
            Update::RetrySession(peer, id) => {
                self.emit_lifecycle(&peer, LifecycleEvent::RetryTimerElapsed { id }, cx);
                return;
            }
            Update::EndedHosted(peer, key, result) => {
                self.ending_hosted.remove(&(peer.clone(), key));
                if peer != LOCAL_TERMINAL && !self.peers.contains_key(&peer) {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.remove_hosted(&peer, key);
                        if let Some(id) = self
                            .sessions
                            .values()
                            .find(|s| s.peer == peer && s.key == key)
                            .map(|s| s.id)
                        {
                            self.dismiss_session(id, cx);
                        }
                    }
                    Err(e) => Toast::show(format!("Couldn’t end session: {e}"), self.window, cx),
                }
                self.refresh_sessions();
            }
            Update::Hosted(peer, request, keys) => {
                let Some(ended) = self.listing_peers.get_mut(&peer).and_then(|list| list.finish(request)) else {
                    return;
                };
                self.listing_peers.remove(&peer);
                if (peer != LOCAL_TERMINAL && !self.peers.contains_key(&peer)) || !self.peer_connection(&peer).is_connected() {
                    return;
                }
                if let Some(mut keys) = keys {
                    keys.retain(|k| !ended.contains(k));
                    let lifecycles = &self.lifecycles;
                    if let Err(e) = self.session_names.retain(&peer, |k| {
                        keys.contains(&k)
                            || self.sessions.values().any(|s| {
                                s.peer == peer
                                    && s.key == k
                                    && lifecycles
                                        .get(&s.peer)
                                        .and_then(|l| l.session_state(s.id))
                                        .is_some_and(SessionState::is_open)
                            })
                    }) {
                        log::warn!("Cleaning up session titles: {e}");
                    }
                    let recovered = self.session_list_errors.remove(&peer);
                    if !recovered && self.hosted.get(&peer) == Some(&keys) {
                        return;
                    }
                    self.hosted.insert(peer, keys);
                } else if !self.session_list_errors.insert(peer) {
                    return;
                }
            }
            Update::Output(attachment, bytes) => {
                let id = attachment.session;
                self.confirm_terminal_output(attachment, cx);
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.screen.process(&bytes);
                    let visible = self.page == Page::Terminal(id) && *ACTIVITY_VISIBLE.borrow();
                    let reply = s.screen.finish_batch_with_clipboard(|_, text| {
                        if visible
                            && theme::terminal_controls(cx).remote_clipboard
                            && let Err(error) = gpui_mobile::packages::clipboard::set_text(&text)
                        {
                            Toast::show(error, self.window, cx);
                        }
                    });
                    let belled = s.screen.take_bell();
                    if belled && visible && theme::terminal_controls(cx).terminal_bell {
                        if s.bell.ring_in(
                            move |this: &mut Mobile| {
                                this.sessions.get_mut(&id).map(|s| &mut s.bell)
                            },
                            cx,
                        ) {
                            let _ = activity_action(&self.android, ActivityAction::TerminalBell);
                        }
                    }
                    if !reply.is_empty() {
                        let _ = s.input.send(Frame::Data(reply));
                    }
                }
                if !self.refresh_terminal_title(id, cx) && self.page != Page::Terminal(id) {
                    return;
                }
            }
            Update::History(attachment, mut screen) => {
                let id = attachment.session;
                self.confirm_terminal_output(attachment, cx);
                if let Some(session) = self.sessions.get_mut(&id) {
                    screen.font = session.screen.font.clone();
                    screen.palette = session.screen.palette;
                    screen.resize(session.grid_size());
                    let old = std::mem::replace(&mut session.screen, *screen);
                    self.rt.spawn_blocking(move || drop(old));
                }
                if !self.refresh_terminal_title(id, cx) && self.page != Page::Terminal(id) {
                    return;
                }
            }
            Update::ForwardChanged {
                selected,
                invalidated,
                result,
            } => {
                self.rule_form.saving = false;
                if let Page::ForwardEdit {
                    owner: Some(peer),
                    scope,
                } = &self.page
                    && peer == &selected
                {
                    match result {
                        Ok(()) => {
                            let scope = scope.clone();
                            if scope.is_none() && self.forward_filters.scope.device.is_some() {
                                self.forward_filters.scope.device = Some(selected);
                            }
                            self.navigate(Page::Forwards(scope), cx);
                        }
                        Err(error) => {
                            Toast::show(error, self.window, cx);
                            for id in &invalidated {
                                self.forwards.invalidate(id);
                            }
                        }
                    }
                } else {
                    if let Err(error) = result {
                        Toast::show(error, self.window, cx);
                    }
                    // A list opened while the save was pending may still contain its previous rules.
                    for id in &invalidated {
                        self.forwards.invalidate(id);
                    }
                    self.sync_forwards(true);
                }
            }
            Update::ForwardRules(peer, request, result) => {
                if !self.forwards.complete(&peer, request, result) {
                    return;
                }
            }
            Update::Reconnected { id, name, result } => {
                self.reconnecting.remove(&id);
                match result {
                    Ok((paths, conn_state)) => {
                        let label = self
                            .peers
                            .get(&id)
                            .map_or(name.as_str(), |peer| peer.name.as_str());
                        self.connection_history.record_peer(&id, &paths);
                        self.presence.paths.insert(id.clone(), paths.clone());
                        self.presence.states.insert(id.clone(), conn_state);
                        Toast::show(
                            paxri_pages::connections::reconnect_toast(label, &paths),
                            self.window,
                            cx,
                        );
                        self.emit_lifecycle(
                            &id,
                            LifecycleEvent::ConnectionChanged(conn_state),
                            cx,
                        );
                        self.dispatch_all_pending(cx);
                        self.refresh_sessions();
                        self.forwards.invalidate(&id);
                        self.sync_forwards(true);
                    }
                    Err(error) => {
                        Toast::show(
                            format!("Could not reconnect to {name}: {error}"),
                            self.window,
                            cx,
                        );
                    }
                }
            }
            Update::Presence(mut snapshot) => {
                if let Some(events) = snapshot.network_log.take() { self.network_page.receive(events, false); }
                self.hosted.retain(|peer, _| peer == LOCAL_TERMINAL || snapshot.online(peer));
                self.connection_history.record(
                    snapshot
                        .paths
                        .iter()
                        .map(|(id, paths)| (id.as_str(), paths.as_slice())),
                );
                let mut peer_ids: BTreeSet<String> = self.peers.keys().cloned().collect();
                peer_ids.extend(snapshot.states.keys().cloned());
                peer_ids.extend(self.lifecycles.keys().cloned());
                peer_ids.remove(LOCAL_TERMINAL);
                let next_states: Vec<(String, PeerConnectionState)> = peer_ids
                    .into_iter()
                    .map(|peer| {
                        let state = snapshot.state_for(&peer);
                        (peer, state)
                    })
                    .collect();
                self.presence = snapshot;
                self.sync_relay_editor(cx);
                for (peer, state) in next_states {
                    self.emit_lifecycle(&peer, LifecycleEvent::ConnectionChanged(state), cx);
                }
                self.dispatch_all_pending(cx);
                self.refresh_sessions();
                if matches!(self.page, Page::Settings)
                    || matches!(
                        self.page,
                        Page::SettingsCategory(section)
                            if !matches!(section, paxri_pages::settings::catalog::GATEWAY | paxri_pages::settings::catalog::NETWORK)
                    )
                {
                    return;
                }
            }
            Update::SessionGone(AttachmentId {
                session: id,
                generation,
            }) => {
                if let Some(peer) = self.sessions.get(&id).map(|s| s.peer.clone()) {
                    self.emit_lifecycle(
                        &peer,
                        LifecycleEvent::SessionGone { id, generation },
                        cx,
                    );
                }
            }
            Update::End(
                AttachmentId {
                    session: id,
                    generation,
                },
                result,
            ) => {
                let Some(peer) = self.sessions.get(&id).map(|s| s.peer.clone()) else {
                    return;
                };
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.job = None;
                }
                let end = match result {
                    Ok(code) => StreamEnd::Exited(code),
                    Err(ref e) if e.is::<paxri_terminal::managed::Rejected>() => {
                        StreamEnd::Rejected(e.to_string())
                    }
                    Err(ref e) if e.is::<client::ConnectionReplaced>() => {
                        StreamEnd::ConnectionReplaced
                    }
                    Err(ref e) if e.is::<tokio::time::error::Elapsed>() => StreamEnd::TimedOut,
                    Err(e) => StreamEnd::Disconnected(e.to_string()),
                };
                self.emit_lifecycle(
                    &peer,
                    LifecycleEvent::StreamEnded {
                        id,
                        generation,
                        end,
                    },
                    cx,
                );
            }
        }
        if devices_changed {
            self.sync_forwards(false);
        }
        cx.notify();
    }
}

fn refresh_termux(android: &AndroidApp, state: TermuxState, cx: &mut App) {
    if let Some(id) = cx.global_mut::<PlatformPermissions>().refresh_termux(state)
        && activity_action(android, ActivityAction::CheckTermux(id)).is_err()
    {
        cx.global_mut::<PlatformPermissions>().complete_termux(id, 0);
    }
}

#[unsafe(no_mangle)]
fn android_main(android: AndroidApp) {
    let disk = android.internal_data_path();
    static CLEAN_DOWNLOADS: std::sync::Once = std::sync::Once::new();
    if let Some(dir) = &disk {
        CLEAN_DOWNLOADS.call_once(|| paxri_pages::settings::updates::updater::clean_android_downloads(dir));
    }
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_filter(android_logger::FilterBuilder::new().parse(
                "warn,paxri_android::gateway=info,paxri_native::journal=info,paxri_native::relay=info,paxri_native::gateway::lan_mapping=info,paxri_native::gateway::paths=info,paxri_native::gateway::turn=info,paxri_native::gateway::bulk=info"
            ).build())
            .with_tag("paxri"),
    );
    let handle = GATEWAY.handle();
    // Load local settings/peers and attach to the process-wide embedded gateway
    // immediately so network bootstrap runs in parallel with Vulkan/GPUI init and
    // survives Activity recreation or closing the window.
    gpui_mobile::android::jni::install_panic_hook();
    gpui_mobile::android::jni::init_platform(&android);
    let loaded = disk.as_deref().ok_or_else(|| anyhow::anyhow!("App storage unavailable"))
        .and_then(profile::load)
        .and_then(|config| Ok((profile::SavedDevices::read(&config)?.peers, config)));
    let permissions = loaded.as_ref().map(|(_, config)| config.policy()).unwrap_or_default();
    let (initial_peers, preferences, gateway_policy, initial_native, settings_error) = match loaded {
        Ok((peers, config)) => {
            sync_app_theme(&android, config.gui.appearance);
            DEVICE_NAME.send_modify(|names| names.custom = config.device_name.unwrap_or_default());
            (peers, config.gui, GatewayPolicy::from(&config.gateway),
                config.native, None)
        }
        Err(error) => (Peers::new(), Default::default(), GatewayPolicy::default(), Default::default(),
            Some(format!("Loading settings: {error:#}"))),
    };
    let terminal_zoom = preferences.terminal.zoom.unwrap_or(1.);
    *HARDWARE_CONTROLS.lock().unwrap() = preferences.controls.clone();
    let (tx, rx) = async_channel::bounded(128);
    let cleanup_tx = tx.clone();
    let resume = GATEWAY.attach_ui(
        disk.clone(),
        gateway_policy.clone(),
        Arc::new(AndroidGatewayHost),
        tx.clone(),
    );
    let initial_gateway_status = GATEWAY.status();
    let platform = gpui_mobile::android::jni::shared_platform().unwrap();
    // A busy PTY must not crowd out Back, pairing or window-inset events.
    let (controls, platform_events) = async_channel::unbounded();
    *BRIDGE.lock().unwrap() = Some(controls.clone());
    CAN_GO_BACK.store(false, Ordering::Release);
    Application::with_platform(platform.into_rc()).run(move |cx| {
        theme::install(preferences, cx);
        // onResume can run before the UI event channel exists.
        cx.set_global(PlatformPermissions {
            battery_unrestricted: load_battery_unrestricted(&android),
            ..Default::default()
        });
        refresh_termux(&android, termux_state(), cx);
        let activity = android.clone();
        Toast::set_native(
            move |message| activity_action(&activity, ActivityAction::Toast(message)).is_ok(),
            cx,
        );
        cx.open_window_sync(WindowOptions::default(), move |window, cx| {
            theme::observe(window);
            if let Some(error) = settings_error {
                Toast::show(error, window.window_handle(), cx);
            }
            cx.new(|cx| {
                let event_task = cx.spawn(async move |this, cx| {
                    while let Ok(event) = tokio::select! {
                        control = platform_events.recv() => control,
                        network = rx.recv() => network,
                    } {
                        if this
                            .update(cx, |this: &mut Mobile, cx| this.update(event, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                });
                // Cancel the receiver on its owner thread before network shutdown
                // can wake it from a Tokio worker after the window has gone.
                cx.on_release(move |_, _| drop(event_task)).detach();
                cx.observe_global::<ActiveDropdown>(|this: &mut Mobile, cx| {
                    this.sync_back(cx);
                    cx.notify();
                })
                .detach();
                Mobile::bind_terminal_shortcuts(cx);
                let ui_font = fonts::init(cx);
                let font = cx
                    .global::<theme::fonts::MonospaceFonts>()
                    .resolve(&theme::current(cx).terminal);
                let terminal_settings = paxri_pages::settings::terminal::TerminalSettings::new(
                    |view: &mut Mobile, change, cx| {
                        view.change_gui(change, cx);
                    },
                    cx,
                );
                let names = DEVICE_NAME.borrow().clone();
                let name_input = paxri_ui::components::input::Input::setting(&names.system, cx);
                name_input.update(cx, |input, cx| input.set_text(&names.custom, cx));
                let node_editors = paxri_pages::settings::relays::NodeEditors::new(cx);
                node_editors.sync(initial_native.directory_urls.as_deref(), initial_native.configured_relays(),
                    initial_native.turn.urls.as_deref(), None, None, cx);
                for editor in node_editors.all() {
                    cx.subscribe(editor, |v: &mut Mobile, editor, change: &paxri_config::NativeChange, cx| {
                        let result = v.save_native(change.clone(), cx);
                        editor.update(cx, |e, cx| e.finish(&result, cx));
                    }).detach();
                }
                use gpui_mobile::KeyboardType;
                let device_filters = DeviceFilters::new("Search devices…", cx);
                let forward_filters = ForwardFilters::for_forwards(cx);
                let session_filters = SessionFilters::new("Search sessions…", cx);
                let network_search = paxri_pages::network::NetworkSearch::new(|v: &mut Mobile| &mut v.network_page, cx);
                let mut inputs = vec![
                    (network_search.nodes.clone(), KeyboardType::Default),
                    (network_search.logs.clone(), KeyboardType::Default),
                    (name_input.clone(), KeyboardType::Default),
                    (node_editors.relays.read(cx).input.clone(), KeyboardType::Default),
                    (node_editors.sources.read(cx).input.clone(), KeyboardType::Default),
                    (node_editors.turn.read(cx).input.clone(), KeyboardType::Default),
                    (forward_filters.search.clone(), KeyboardType::Default),
                    (device_filters.search.clone(), KeyboardType::Default),
                    (session_filters.search.clone(), KeyboardType::Default),
                ];
                let rule_form = forwards::RuleForm::new(cx);
                inputs.extend(
                    rule_form
                        .inputs
                        .iter()
                        .map(|input| (input.clone(), KeyboardType::Default)),
                );
                for (field, keyboard) in terminal_settings.numbers.iter().zip([
                    KeyboardType::Decimal,
                    KeyboardType::NumberPad,
                    KeyboardType::NumberPad,
                ]) {
                    inputs.push((field.read(cx).input.clone(), keyboard));
                }
                for (input, keyboard) in inputs {
                    Mobile::bind_input(&input, keyboard, cx);
                }
                let contacts = cx.new(|_| controls::Contacts::default());
                cx.observe(&contacts, |_, _, cx| cx.notify()).detach();
                cx.subscribe(&contacts, |this, _, action, cx| this.key_action(action, cx)).detach();
                let mut mobile = Mobile {
                    app_updates: paxri_pages::settings::updates::Updates::new(handle.clone(), disk.clone(), cx),
                    name_input,
                    node_editors,
                    saved_native: initial_native,
                    permissions,
                    gateway_status: initial_gateway_status,
                    gateway_policy,
                    gateway_details: paxri_ui::components::Disclosure::new(cx),
                    data_dir: disk,
                    terminal_zoom,
                    session_names: paxri_pages::sessions::title::SessionTitles::open(
                        android
                            .internal_data_path()
                            .map(|dir| dir.join("session-titles.json")),
                    ),
                    ending_hosted: BTreeSet::new(),
                    reconnecting: BTreeSet::new(),
                    android,
                    window: window.window_handle(),
                    ui_font,
                    font,
                    touch_area: None,
                    keyboard_on_entry: None,
                    selection_handles: None,
                    rt: handle,
                    client: None,
                    updates: tx,
                    peers: initial_peers,
                    presence: Presence::default(),
                    lifecycles: BTreeMap::new(),
                    sessions: BTreeMap::new(),
                    last_session_number: BTreeMap::new(),
                    hosted: BTreeMap::new(),
                    listing_peers: BTreeMap::new(),
                    session_list_errors: BTreeSet::new(),
                    device_filters,
                    forward_filters,
                    session_filters,
                    terminal_return: Page::Devices,
                    forwards: Default::default(),
                    rule_form,
                    page: Page::Devices,
                    route: Router::default(),
                    keybar_motion: ControlMotion::new(),
                    contacts,
                    chord: controls::Chord::default(),
                    key_reveal: controls::Reveal::default(),
                    pending_keys: BTreeMap::new(),
                    next_key: 0,
                    floating_motion: ControlMotion::new(),
                    drawer: Drawer::default(),
                    network_search,
                    network_drag: None,
                    detail_return_peer: None,
                    connection_history: Default::default(),
                    network_page: Default::default(),
                    modal: None,
                    modal_motion: Default::default(),
                    drawer_scroll: ScrollHandle::new(),
                    settings_scroll: ScrollHandle::new(),
                    bottom_inset: 0.,
                    dark_system_bar_icons: None,
                    editing_input: None,
                    keybar: theme::current(cx).keybar.unwrap_or_default(),
                    key_editor: None,
                    terminal_settings,
                    shell_form: None,
                    generation: 0,
                    pairing: None,
                };
                if let Some((client, target)) = resume {
                    mobile.restore_terminal(client, target, window, cx);
                }
                mobile
            })
        })
        .expect("open Android window");
        cx.activate(true);
    });
    // Android may have started the replacement window before destroying this one.
    {
        let mut bridge = BRIDGE.lock().unwrap();
        if bridge
            .as_ref()
            .is_some_and(|active| active.same_channel(&controls))
        {
            bridge.take();
            CAN_GO_BACK.store(false, Ordering::Release);
        }
    }
    GATEWAY.detach_ui(&cleanup_tx);
    controls.close();
    gpui_mobile::set_text_input_callback(None);
    gpui_mobile::android::jni::shutdown_platform();
}
