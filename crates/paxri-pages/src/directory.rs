//! Search and scope controls shared by the desktop and Android directories.
use crate::devices;
use crate::sessions::lifecycle::{SessionState, SessionStatus};
use gpui::{prelude::*, *};
use paxri_config::DevicePlatform;
use paxri_ui::components::{
    Button, Dropdown, DropdownContent, DropdownState, DropdownTrigger, FilterToolbar, Icon, Select,
    Ui, input::Input,
};
use std::collections::BTreeMap;

mod sessions;
pub use sessions::{DeviceSessions, SessionEntries, SessionListRequest, SessionRow};

#[derive(Default)]
pub struct SessionScope {
    pub device: Option<String>,
    pub state: Option<SessionStatus>,
}

/// A gateway lists shell keys. Only a local view knows whether its attachment is ready.
fn session_entries<'a, K: Ord, V>(
    name: SharedString,
    hosted: impl IntoIterator<Item = (K, bool)>,
    local: impl IntoIterator<Item = (K, SharedString, &'a SessionState, V)>,
) -> BTreeMap<K, (SharedString, SessionStatus, Option<V>)> {
    let mut entries: BTreeMap<_, _> = hosted
        .into_iter()
        .map(|(key, stopping)| {
            let status = if stopping { SessionStatus::Stopping } else { SessionStatus::Detached };
            (key, (name.clone(), status, None))
        })
        .collect();
    for (key, title, state, view) in local {
        entries.insert(key, (title, state.status(), Some(view)));
    }
    entries
}

pub fn named_session_entries<'a, V>(
    name: SharedString,
    scope: &str,
    titles: &crate::sessions::title::SessionTitles,
    hosted: impl IntoIterator<Item = (paxri_control::terminal::managed::Key, bool)>,
    local: impl IntoIterator<Item = (paxri_control::terminal::managed::Key, SharedString, &'a SessionState, V)>,
) -> SessionEntries<V> {
    let mut entries = session_entries(name.clone(), hosted, local);
    for (&key, (title, _, local)) in &mut entries {
        if local.is_none()
            && let Some(saved) = titles.get(scope, key)
        {
            *title = saved.label(&name);
        }
    }
    entries
}

pub struct ListFilters<T> {
    pub search: Entity<Input>,
    pub scope: T,
}

impl<T: Default + 'static> ListFilters<T> {
    pub fn new<V: 'static>(placeholder: &str, cx: &mut Context<V>) -> Self {
        let search = Input::search(placeholder, cx);
        cx.observe(&search, |_, _, cx| cx.notify()).detach();
        Self {
            search,
            scope: T::default(),
        }
    }

    pub fn reset(&mut self, cx: &mut App) {
        self.search.update(cx, |input, cx| input.set_text("", cx));
        self.scope = T::default();
    }

    pub fn query(&self, cx: &App) -> String {
        self.search.read(cx).text().trim().to_lowercase()
    }
}

pub fn contains_terms(query: &str, fields: String) -> bool {
    let text = fields.to_lowercase();
    query.split_whitespace().all(|term| text.contains(term))
}

pub type DeviceFilters = ListFilters<Option<DevicePlatform>>;
pub type SessionFilters = ListFilters<SessionScope>;
pub type DeviceOption = (String, String, DevicePlatform);

impl DeviceFilters {
    pub fn matches(
        &self,
        query: &str,
        name: &str,
        alias: &str,
        id: &str,
        platform: DevicePlatform,
        state: &str,
    ) -> bool {
        self.scope.is_none_or(|system| system == platform)
            && (query.is_empty()
                || contains_terms(
                    query,
                    format!("{name} {alias} {id} {} {state}", platform.label()),
                ))
    }

    pub fn controls<V: 'static>(
        &self,
        access: fn(&mut V) -> &mut Self,
        cx: &Context<V>,
    ) -> FilterToolbar {
        let mut systems = Select::new(
            "system",
            Some(self.scope),
            cx.listener(move |v, system: &Option<DevicePlatform>, _, cx| {
                access(v).scope = *system;
                cx.notify();
            }),
        )
        .option(None, "All systems");
        for system in [
            DevicePlatform::Android,
            DevicePlatform::Windows,
            DevicePlatform::Linux,
            DevicePlatform::MacOs,
            DevicePlatform::Web,
            DevicePlatform::Unknown,
        ] {
            systems = systems.option_with_icon(Some(system), system.label(), Icon::device(system));
        }
        let owner = cx.weak_entity();
        FilterToolbar::new(
            "device-filters",
            "Filter devices",
            &self.search,
            usize::from(self.scope.is_some()),
        )
        .group("System", systems)
        .clear(move |_, cx| {
            let _ = owner.update(cx, |v, cx| {
                access(v).scope = None;
                cx.notify();
            });
        })
    }
}

impl SessionFilters {
    pub fn for_device(&mut self, device: Option<String>, cx: &mut App) {
        self.reset(cx);
        self.scope.device = device;
    }

    pub fn controls<V: 'static>(
        &self,
        options: &[DeviceOption],
        access: fn(&mut V) -> &mut Self,
        cx: &Context<V>,
    ) -> FilterToolbar {
        let mut devices = Select::new(
            "device",
            Some(self.scope.device.clone()),
            cx.listener(move |v, peer: &Option<String>, _, cx| {
                access(v).scope.device = peer.clone();
                cx.notify();
            }),
        )
        .option(None, "All devices");
        for (id, name, platform) in options {
            devices =
                devices.option_with_icon(Some(id.clone()), name.clone(), Icon::device(*platform));
        }
        let mut states = Select::new(
            "state",
            Some(self.scope.state),
            cx.listener(move |v, state: &Option<SessionStatus>, _, cx| {
                access(v).scope.state = *state;
                cx.notify();
            }),
        )
        .option(None, "All states");
        for state in SessionStatus::ALL {
            states = states.option(Some(state), state.label());
        }
        let owner = cx.weak_entity();
        let active =
            usize::from(self.scope.device.is_some()) + usize::from(self.scope.state.is_some());
        FilterToolbar::new("session-filters", "Filter sessions", &self.search, active)
            .group("Device", devices)
            .group("State", states)
            .clear(move |_, cx| {
                let _ = owner.update(cx, |v, cx| {
                    access(v).scope = SessionScope::default();
                    cx.notify();
                });
            })
    }
}

pub fn session_launcher(
    ui: Ui,
    options: Vec<DeviceOption>,
    open: impl Fn(&String, &mut Window, &mut App) + 'static,
) -> Option<AnyElement> {
    (!options.is_empty()).then(|| {
        SessionLauncher::new(devices::new_session_button(ui), options, open)
            .above_end()
            .into_any_element()
    })
}

type OpenSession = std::rc::Rc<dyn Fn(&String, &mut Window, &mut App)>;

#[derive(IntoElement)]
pub struct SessionLauncher {
    trigger: Button,
    options: Vec<DeviceOption>,
    open: OpenSession,
    above_end: bool,
}

impl SessionLauncher {
    pub fn new(
        trigger: Button,
        options: Vec<DeviceOption>,
        open: impl Fn(&String, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            trigger,
            options,
            open: std::rc::Rc::new(open),
            above_end: false,
        }
    }

    fn above_end(mut self) -> Self {
        self.above_end = true;
        self
    }
}

impl RenderOnce for SessionLauncher {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let menu_id = if self.above_end {
            "new-session-menu"
        } else {
            "tab-session-menu"
        };
        let state = DropdownState::local(menu_id.into(), window, cx);
        if self.options.len() == 1 {
            let (id, _, _) = self.options.remove(0);
            if state.read(cx).is_open() {
                state.update(cx, DropdownState::dismiss);
            }
            return self
                .trigger
                .on_click(move |_, w, cx| (self.open)(&id, w, cx))
                .into_any_element();
        }
        let mut menu = DropdownContent::new();
        for (id, name, platform) in self.options {
            let open = self.open.clone();
            menu = menu.item(
                SharedString::from(id.clone()),
                Icon::device(platform).label(name),
                move |w, cx| open(&id, w, cx),
            );
        }
        let button = self.trigger.pressed(state.read(cx).is_open());
        let menu = Dropdown::new(&state, DropdownTrigger::new(button), menu);
        if self.above_end {
            menu.above_end()
        } else {
            menu.align_start()
        }
        .into_any_element()
    }
}

pub fn count_summary(
    shown: usize,
    total: usize,
    filtered: bool,
    singular: &str,
    plural: &str,
) -> String {
    let unit = if total == 1 { singular } else { plural };
    if filtered && total > 0 {
        format!("{shown} of {total} {unit}")
    } else {
        format!("{total} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::{SessionState, SessionStatus, contains_terms, count_summary, session_entries};

    #[test]
    fn gateway_listing_cannot_turn_a_reconnecting_view_open() {
        use crate::sessions::lifecycle::{LifecycleEffect, LifecycleEvent, PeerConnectionState, PeerLifecycle};
        let status = |peer: &PeerLifecycle| {
            let rows = session_entries("pi".into(), [(1, false)], [(1, "shell".into(), peer.session_state(1).unwrap(), 42)]);
            assert_eq!(rows[&1].2, Some(42));
            rows[&1].1
        };
        let mut peer = PeerLifecycle::default();
        peer.handle(LifecycleEvent::ConnectionChanged(PeerConnectionState::Connected { connection_id: 10 }));
        peer.handle(LifecycleEvent::OpenSession { id: 1, attach: false });
        assert_eq!(status(&peer), SessionStatus::Starting);
        peer.handle(LifecycleEvent::HostConfirmed { id: 1, generation: 0 });
        assert_eq!(status(&peer), SessionStatus::Attaching);
        peer.handle(LifecycleEvent::SessionConnected { id: 1, generation: 0 });
        assert_eq!(status(&peer), SessionStatus::Open);
        peer.handle(LifecycleEvent::ConnectionChanged(PeerConnectionState::Disconnected));
        assert_eq!(status(&peer), SessionStatus::Reconnecting);
        assert_eq!(peer.session_state(1).unwrap().description(peer.connection()), "Reconnecting · Device offline");
        peer.handle(LifecycleEvent::ConnectionChanged(PeerConnectionState::Connected { connection_id: 11 }));
        let retry = peer.handle(LifecycleEvent::DispatchPending { active_session: None, visible: true });
        assert_eq!(retry, [LifecycleEffect::SpawnAttach { id: 1, generation: 1, connection_id: 11 }]);
        peer.handle(LifecycleEvent::SessionConnected { id: 1, generation: 0 });
        assert_eq!(status(&peer), SessionStatus::Reconnecting);
        peer.handle(LifecycleEvent::SessionConnected { id: 1, generation: 1 });
        assert_eq!(status(&peer), SessionStatus::Open);
        peer.handle(LifecycleEvent::UserStop { id: 1 });
        assert_eq!(status(&peer), SessionStatus::Stopping);
    }

    #[test]
    fn session_list_preserves_local_titles_and_picks_the_live_target() {
        let entries = session_entries(
            "Device".into(),
            [(1, false), (2, false), (4, false), (5, true)],
            [
                (1, "editor".into(), &SessionState::Active, 11),
                (2, "shell".into(), &SessionState::Ended("Rejected".into()), 22),
                (3, "logs".into(), &SessionState::Ended("Exited".into()), 33),
            ],
        );
        assert_eq!(entries.len(), 5);
        assert_eq!(
            entries[&1],
            ("editor".into(), SessionStatus::Open, Some(11))
        );
        assert_eq!(
            entries[&2],
            ("shell".into(), SessionStatus::Ended, Some(22))
        );
        assert_eq!(
            entries[&3],
            ("logs".into(), SessionStatus::Ended, Some(33))
        );
        assert_eq!(
            entries[&4],
            ("Device".into(), SessionStatus::Detached, None)
        );
        assert_eq!(entries[&5], ("Device".into(), SessionStatus::Stopping, None));
    }

    #[test]
    fn search_terms_can_match_different_fields_in_any_order() {
        let fields = "RaspberryPi Linux CAFE Connected".to_owned();
        assert!(contains_terms("cafe  linux rasp", fields.clone()));
        assert!(!contains_terms("rasp offline", fields));
    }

    #[test]
    fn count_summary_formats_totals_and_filtered_subsets() {
        assert_eq!(count_summary(0, 0, false, "session", "sessions"), "0 sessions");
        assert_eq!(count_summary(1, 1, false, "session", "sessions"), "1 session");
        assert_eq!(count_summary(3, 3, false, "session", "sessions"), "3 sessions");
        assert_eq!(count_summary(1, 3, true, "session", "sessions"), "1 of 3 sessions");
        assert_eq!(count_summary(0, 1, true, "rule", "rules"), "0 of 1 rule");
        assert_eq!(count_summary(0, 0, true, "rule", "rules"), "0 rules");
    }
}
