use crate::directory::{DeviceOption, ListFilters, contains_terms};
use gpui::{prelude::*, *};
use paxri_config::{DevicePlatform, ListenPorts, TargetPorts};
use paxri_control::{Direction, ForwardProtocol, ForwardStatus};
use paxri_ui::components::{
    DropdownContent, FilterToolbar, Icon, Select, Ui, input::Input, list_title, single_line, tooltip,
};
use paxri_ui::theme::{BADGE_RADIUS, BUTTON_HEIGHT, SPACE_2, SPACE_3, TextRole, TypographyExt};

pub const LISTEN_HINT: &str = "8080 or IP:ports";
pub const TARGET_HINT: &str = "3000 or host:ports";

pub fn port_help(new_rule: bool) -> &'static str {
    if new_rule {
        "Leave either side blank to use the same ports on 127.0.0.1. To map different ports, enter both sides in order, e.g. 8000-8002,9000 → 3000-3002,5000."
    } else {
        "Enter the same number of ports on both sides. Ports are paired in order, e.g. 8000-8002,9000 → 3000-3002,5000."
    }
}

pub const NARROW_WIDTH: Pixels = px(700.);

#[derive(Default)]
pub struct ForwardScope {
    pub device: Option<String>,
    pub direction: Option<Direction>,
    pub state: Option<&'static str>,
}

impl ForwardScope {
    pub fn active_count(&self) -> usize {
        usize::from(self.device.is_some())
            + usize::from(self.direction.is_some())
            + usize::from(self.state.is_some())
    }
}

pub type ForwardFilters = ListFilters<ForwardScope>;

impl ForwardFilters {
    pub fn for_forwards<V: 'static>(cx: &mut Context<V>) -> Self {
        Self::new("Search device or port…", cx)
    }

    pub fn for_device(&mut self, device: Option<String>, cx: &mut App) {
        self.reset(cx);
        self.scope.device = device;
    }

    pub fn has_selections(&self) -> bool {
        self.scope.active_count() > 0
    }

    pub fn matches(
        &self,
        device: &str,
        id: &str,
        rule: &ForwardStatus,
        display_name: &str,
        query: &str,
    ) -> bool {
        let state = if rule.enabled() && rule.error.is_some() {
            "Error"
        } else {
            rule.state().trim_end_matches('…')
        };
        if self.scope.device.as_ref().is_some_and(|peer| peer != device)
            || self
                .scope
                .direction
                .is_some_and(|direction| direction != rule.direction)
            || self.scope.state.is_some_and(|selected| selected != state)
        {
            return false;
        }
        if query.is_empty() {
            return true;
        }
        let direction = match rule.direction {
            Direction::Local => "forward",
            Direction::Remote => "reverse",
        };
        let label = rule.display_name(id);
        let ports = range_search_terms(&rule.listen, &rule.target);
        contains_terms(
            query,
            format!(
                "{id} {label} {display_name} {} {} {} {} {direction} {state} {} {} {ports}",
                rule.peer,
                rule.listen,
                rule.bound.as_deref().unwrap_or(""),
                rule.target,
                rule.state(), rule.protocol.label()
            ),
        )
    }

    pub fn toolbar<V: 'static>(
        &self,
        options: &[DeviceOption],
        access: fn(&mut V) -> &mut Self,
        cx: &Context<V>,
    ) -> FilterToolbar {
        let mut devices = Select::new(
            "forward-device-filter",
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
        let directions = Select::new(
            "forward-direction-filter",
            Some(self.scope.direction),
            cx.listener(move |v, direction: &Option<Direction>, _, cx| {
                access(v).scope.direction = *direction;
                cx.notify();
            }),
        )
        .option(None, "Any direction")
        .option(Some(Direction::Local), "Forward")
        .option(Some(Direction::Remote), "Reverse");
        let mut states = Select::new(
            "forward-state-filter",
            Some(self.scope.state),
            cx.listener(move |v, state: &Option<&'static str>, _, cx| {
                access(v).scope.state = *state;
                cx.notify();
            }),
        )
        .option(None, "Any state");
        for state in ["Listening", "Connecting", "Paused", "Error"] {
            states = states.option(Some(state), state);
        }

        let owner = cx.weak_entity();
        FilterToolbar::new(
            "forward-filters",
            "Filter forwarding rules",
            &self.search,
            self.scope.active_count(),
        )
        .group("Device", devices)
        .group("Direction", directions)
        .group("State", states)
        .clear(move |_, cx| {
            let _ = owner.update(cx, |v, cx| {
                access(v).scope = ForwardScope::default();
                cx.notify();
            });
        })
    }
}

pub fn endpoint_labels(direction: Direction) -> (&'static str, &'static str) {
    match direction {
        Direction::Local => ("Listen on this device", "Target on peer"),
        Direction::Remote => ("Listen on peer", "Target on this device"),
    }
}

pub fn direction_summary(direction: Direction, peer: &str) -> String {
    match direction {
        Direction::Local => format!(
            "Opens a new port on this device to reach an existing service on {peer}."
        ),
        Direction::Remote => format!(
            "Opens a new port on {peer} to reach an existing service on this device."
        ),
    }
}

pub fn direction_help(peer: &str) -> String {
    format!(
        "Forward: {}\nReverse: {}",
        direction_summary(Direction::Local, peer),
        direction_summary(Direction::Remote, peer),
    )
}

pub fn direction_select(
    id: impl Into<ElementId>,
    direction: Direction,
    change: impl Fn(&Direction, &mut Window, &mut App) + 'static,
) -> Select<Direction> {
    Select::new(id, direction, change)
        .option(Direction::Local, "Forward")
        .option(Direction::Remote, "Reverse")
}

pub fn protocol_select(
    protocol: ForwardProtocol,
    change: impl Fn(&ForwardProtocol, &mut Window, &mut App) + 'static,
) -> Select<ForwardProtocol> {
    Select::new("forward-protocol", protocol, change)
        .option(ForwardProtocol::Tcp, "TCP")
        .option(ForwardProtocol::Udp, "UDP")
        .option(ForwardProtocol::Both, ForwardProtocol::Both.label())
}

pub fn device_select(
    id: impl Into<ElementId>,
    selected: impl Into<Option<String>>,
    placeholder: impl Into<SharedString>,
    options: &[DeviceOption],
    change: impl Fn(&String, &mut Window, &mut App) + 'static,
) -> Select<String> {
    let mut devices = Select::new(id, selected, change).placeholder(placeholder);
    for (id, name, platform) in options {
        devices = devices.option_with_icon(id.clone(), name.clone(), Icon::device(*platform));
    }
    devices
}

pub fn parse_endpoints(listen: &str, target: &str, new_rule: bool) -> Result<(ListenPorts, TargetPorts), String> {
    let (listen, target) = (listen.trim(), target.trim());
    if !new_rule && (listen.is_empty() || target.is_empty()) {
        return Err("Enter both listen and target ports when editing a rule".into());
    }
    let listen = (!listen.is_empty()).then(|| listen.parse()).transpose().map_err(|e| format!("Listen: {e}"))?;
    let target = (!target.is_empty()).then(|| target.parse()).transpose().map_err(|e| format!("Target: {e}"))?;
    paxri_config::resolve_forward_ports(listen, target)
}

fn port_hints(listen: &str, target: &str, new_rule: bool) -> (Option<String>, Option<String>) {
    let (listen, target) = (listen.trim(), target.trim());
    if new_rule && listen.is_empty() != target.is_empty()
        && let Ok((l, t)) = parse_endpoints(listen, target, true)
    {
        return (listen.is_empty().then(|| l.to_string()), target.is_empty().then(|| t.to_string()));
    }
    (None, None)
}

/// Show the inferred endpoint without writing into the text buffer. Clearing an
/// override resumes the preview, and editing the other side never overwrites it.
pub fn watch_port_defaults<T: 'static>(
    listen: &Entity<Input>, target: &Entity<Input>, new_rule: fn(&T) -> bool, cx: &mut Context<T>,
) {
    for input in [listen, target] {
        let (listen, target) = (listen.downgrade(), target.downgrade());
        cx.observe(input, move |form, _, cx| {
            let (Some(listen), Some(target)) = (listen.upgrade(), target.upgrade()) else { return };
            let (l, t) = port_hints(listen.read(cx).text(), target.read(cx).text(), new_rule(form));
            listen.update(cx, |input, cx| input.set_placeholder(l.as_deref().unwrap_or(LISTEN_HINT), cx));
            target.update(cx, |input, cx| input.set_placeholder(t.as_deref().unwrap_or(TARGET_HINT), cx));
        }).detach();
    }
}

// The displayed range omits intermediate ports. Keep them searchable, too.
fn range_search_terms(listen: &str, target: &str) -> String {
    use std::fmt::Write;
    let mut terms = String::new();
    if [listen, target].iter().any(|s| s.rsplit(':').next().is_some_and(|ports| ports.contains('-')))
        && let Ok((listen, target)) = parse_endpoints(listen, target, false)
    {
        for (address, dest) in listen.iter().zip(target.iter()) {
            let _ = write!(terms, "{address} {dest} ");
        }
    }
    terms
}

/// Choose the optional protocol field for a forwarding create/edit request.
/// Creating (including moving a rule to another device) omits TCP for backward compatibility
/// while always sending non-TCP protocols; in-place edits only send a protocol when changed.
pub fn protocol_for_save(
    protocol: ForwardProtocol,
    original: ForwardProtocol,
    create: bool,
) -> Option<ForwardProtocol> {
    if create {
        (!protocol.is_tcp()).then_some(protocol)
    } else {
        (protocol != original).then_some(protocol)
    }
}

/// Moving an enabled rule that listens on the local device to another device would
/// conflict with its own active listener unless the old rule is paused first.
pub fn needs_pause_before_move(
    was_enabled: bool,
    old_direction: Direction,
    new_direction: Direction,
) -> bool {
    was_enabled && old_direction == Direction::Local && new_direction == Direction::Local
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForwardRowState {
    Listening,
    Connecting,
    Paused,
    Error,
}

impl ForwardRowState {
    fn of(rule: &ForwardStatus) -> Self {
        if !rule.enabled() {
            Self::Paused
        } else if rule.error.is_some() {
            Self::Error
        } else if rule.bound.is_some() {
            Self::Listening
        } else {
            Self::Connecting
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Listening => "Listening",
            Self::Connecting => "Connecting…",
            Self::Paused => "Paused",
            Self::Error => "Error",
        }
    }
}

fn compact_endpoint(addr: &str) -> String {
    for prefix in ["127.0.0.1:", "[::1]:", "localhost:"] {
        if let Some(port) = addr.strip_prefix(prefix) {
            return format!(":{port}");
        }
    }
    addr.to_owned()
}

fn compact_narrow_route(direction: Direction, listen: &str, target: &str, peer: &str) -> String {
    let listen = compact_endpoint(listen);
    let target = compact_endpoint(target);
    match direction {
        Direction::Local => format!("{listen} → {peer} {target}"),
        Direction::Remote => format!("{peer} {listen} → {target}"),
    }
}

fn columns() -> Div {
    div().w_full().min_w_0().flex().gap(SPACE_3).items_center()
}

fn col_rule() -> Div {
    div().min_w_0().flex_1().flex().items_center()
}

fn col_direction() -> Div {
    div().w(px(76.)).flex_none().flex().items_center()
}

fn col_device() -> Div {
    div().min_w_0().w(px(120.)).flex_none().flex().items_center()
}

fn col_protocol() -> Div {
    div().w(px(82.)).flex_none().flex().items_center()
}

fn col_route() -> Div {
    div().min_w_0().flex_1().flex().items_center()
}

fn col_state() -> Div {
    div().min_w_0().w(px(108.)).flex_none().flex().items_center()
}

fn state_dot(ui: Ui, state: ForwardRowState) -> Div {
    let dot = div().size(px(6.)).rounded_full().flex_none();
    match state {
        ForwardRowState::Listening => dot.bg(rgb(ui.colors.success)),
        ForwardRowState::Connecting => dot.bg(rgb(ui.colors.warning)),
        ForwardRowState::Paused => dot
            .border_1()
            .border_color(rgb(ui.colors.muted_foreground)),
        ForwardRowState::Error => dot.bg(rgb(ui.colors.destructive.background)),
    }
}

fn state_indicator(ui: Ui, key: &str, state: ForwardRowState, error: Option<&str>) -> Stateful<Div> {
    let text_color = match state {
        ForwardRowState::Listening | ForwardRowState::Connecting => ui.colors.canvas.foreground,
        ForwardRowState::Paused => ui.colors.muted_foreground,
        ForwardRowState::Error => ui.colors.alert.foreground,
    };
    let tip = error.unwrap_or_else(|| state.label()).to_owned();
    div()
        .id((ElementId::from("state"), SharedString::from(key.to_owned())))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(5.))
        .rounded(BADGE_RADIUS)
        .bg(rgb(ui.colors.accent.background))
        .px(px(6.))
        .py(px(1.))
        .tooltip(tooltip(tip.into()))
        .child(state_dot(ui, state))
        .child(
            single_line(div())
                .text_role(TextRole::Badge)
                .text_color(rgb(text_color))
                .child(state.label()),
        )
}

pub fn table(ui: Ui, narrow: bool, rows: Vec<Div>) -> Div {
    if narrow {
        ui.card_list(rows)
    } else {
        ui.card_list(std::iter::once(forwarding_header(ui)).chain(rows))
    }
}

fn forwarding_header(ui: Ui) -> Div {
    let label = |text: &'static str| {
        div()
            .text_role(TextRole::Badge)
            .text_color(rgb(ui.colors.muted_foreground))
            .child(text)
    };
    let header = columns()
        .child(col_rule().child(label("Rule")))
        .child(col_direction().child(label("Direction")))
        .child(col_protocol().child(label("Protocol")))
        .child(col_device().child(label("Device")))
        .child(col_route().child(label("Route")))
        .child(col_state().child(label("State")));
    div()
        .w_full()
        .min_w_0()
        .px(px(14.))
        .py(px(8.))
        .bg(rgb(ui.colors.accent.background))
        .flex_none()
        .flex()
        .items_center()
        .gap(SPACE_2)
        .child(div().min_w_0().flex_1().child(header))
        .child(div().w(BUTTON_HEIGHT).flex_none())
}

#[allow(clippy::too_many_arguments)]
pub fn row(
    ui: Ui,
    key: String,
    name: &str,
    f: &ForwardStatus,
    display_name: &str,
    platform: DevicePlatform,
    narrow: bool,
    mono: &Font,
    actions: impl IntoElement,
) -> Div {
        let state = ForwardRowState::of(f);
        let paused = state == ForwardRowState::Paused;
        let error = (state == ForwardRowState::Error)
            .then_some(f.error.as_deref())
            .flatten();
        let direction = match f.direction {
            Direction::Local => "Forward",
            Direction::Remote => "Reverse",
        };
        let listen = f.bound.as_deref().unwrap_or(&f.listen);
        let full_route = f.route_for(display_name);
        let line = |column: &'static str, value: String, tip: String, role: TextRole| {
            single_line(div())
                .w_full()
                .text_role(role)
                .when(paused, |d| d.text_color(rgb(ui.colors.muted_foreground)))
                .id((ElementId::from(column), SharedString::from(key.clone())))
                .tooltip(tooltip(tip.into()))
                .child(value)
        };
        let title = list_title(name.to_owned())
            .when(paused, |d| d.text_color(rgb(ui.colors.muted_foreground)))
            .id((ElementId::from("rule"), SharedString::from(key.clone())))
            .tooltip(tooltip(name.to_owned().into()));
        let protocol = f.protocol.label();
        let content = if narrow {
            let route = compact_narrow_route(f.direction, listen, &f.target, display_name);
            let detail_tip = format!("{direction} · {protocol} · {}\n{full_route}", state.label());
            let top = div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(title)
                .child(ui.caption(protocol).font(mono.clone()).flex_none());
            let bottom = div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(state_indicator(ui, &key, state, error))
                .child(
                    ui.caption(route)
                        .font(mono.clone())
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_ellipsis_middle()
                        .id((ElementId::from("route"), SharedString::from(key.clone())))
                        .tooltip(tooltip(detail_tip.into())),
                );
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(top)
                .child(bottom)
                .when_some(error, |body, message| {
                    body.child(
                        ui.caption(message.to_owned())
                            .text_color(rgb(ui.colors.alert.foreground)),
                    )
                })
        } else {
            let route = format!(
                "{} → {}",
                compact_endpoint(listen),
                compact_endpoint(&f.target)
            );
            let device = col_device()
                .gap(px(6.))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .text_color(rgb(ui.colors.muted_foreground))
                        .child(Icon::device(platform).draw(14.)),
                )
                .child(line(
                    "peer",
                    display_name.to_owned(),
                    display_name.to_owned(),
                    TextRole::Body,
                ));
            let fields = columns()
                .child(col_rule().child(title))
                .child(
                    col_direction().child(
                        single_line(div())
                            .text_role(TextRole::Body)
                            .when(paused, |d| d.text_color(rgb(ui.colors.muted_foreground)))
                            .child(direction),
                    ),
                )
                .child(
                    col_protocol().child(
                        single_line(div())
                            .text_role(TextRole::Caption)
                            .font(mono.clone())
                            .when(paused, |d| d.text_color(rgb(ui.colors.muted_foreground)))
                            .child(protocol),
                    ),
                )
                .child(device)
                .child(
                    col_route().child(
                        line("route", route, full_route, TextRole::Caption).font(mono.clone()),
                    ),
                )
                .child(col_state().child(state_indicator(ui, &key, state, error)));
            div().min_w_0().flex_1().child(fields)
        };
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .flex()
            .items_center()
            .gap(if narrow { px(10.) } else { SPACE_2 })
            .px(px(if narrow { 12. } else { 14. }))
            .py(px(if narrow { 11. } else { 10. }))
            .hover(|s| s.bg(rgb(ui.colors.accent.background)))
            .when(narrow, |row| {
                row.child(
                    ui.icon_tile(Icon::Forward, 34., 18.)
                        .when(paused, |icon| icon.opacity(0.55)),
                )
            })
        .child(content)
        .child(div().flex_none().child(actions))
}

#[derive(IntoElement)]
pub struct RuleMenu {
    id: SharedString,
    name: String,
    content: DropdownContent,
}

#[derive(Clone, Copy)]
pub enum RuleAction {
    Edit,
    SetEnabled(bool),
    Remove,
}

impl RuleMenu {
    pub fn new(
        id: String,
        name: &str,
        enabled: bool,
        action: impl Fn(RuleAction, &mut Window, &mut App) + 'static,
    ) -> Self {
        let action = std::rc::Rc::new(action);
        let mut content = DropdownContent::new();
        for (id, icon, label, item) in [
            ("edit", Icon::Pencil, "Edit", RuleAction::Edit),
            (
                "toggle",
                if enabled { Icon::Pause } else { Icon::Play },
                if enabled { "Pause" } else { "Resume" },
                RuleAction::SetEnabled(!enabled),
            ),
            ("remove", Icon::Trash, "Remove", RuleAction::Remove),
        ] {
            let call = action.clone();
            content = content.item(id, icon.label(label), move |w, cx| call(item, w, cx));
        }
        Self {
            id: id.into(),
            name: name.to_owned(),
            content,
        }
    }
}

impl RenderOnce for RuleMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let label = SharedString::from(format!("Actions for {}", self.name));
        Ui::new(window, cx).actions_menu(self.id, label, self.content)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Direction, ForwardProtocol, ForwardRowState, ForwardStatus, compact_endpoint, compact_narrow_route,
        direction_help, direction_summary, endpoint_labels, needs_pause_before_move, parse_endpoints,
        port_hints, protocol_for_save, range_search_terms,
    };

    #[test]
    fn compact_routes_shorten_loopback_and_preserve_explicit_hosts() {
        assert_eq!(compact_endpoint("127.0.0.1:8080"), ":8080");
        assert_eq!(compact_endpoint("[::1]:3000"), ":3000");
        assert_eq!(compact_endpoint("localhost:5173"), ":5173");
        assert_eq!(compact_endpoint("0.0.0.0:8080"), "0.0.0.0:8080");
        assert_eq!(compact_endpoint("10.0.0.5:5432"), "10.0.0.5:5432");
        assert_eq!(
            compact_narrow_route(Direction::Local, "127.0.0.1:8080", "127.0.0.1:3000", "Studio"),
            ":8080 → Studio :3000"
        );
        assert_eq!(
            compact_narrow_route(Direction::Remote, "127.0.0.1:9000", "127.0.0.1:3000", "Studio"),
            "Studio :9000 → :3000"
        );
        assert_eq!(
            compact_narrow_route(Direction::Local, "0.0.0.0:8080", "10.0.0.5:3000", "Studio"),
            "0.0.0.0:8080 → Studio 10.0.0.5:3000"
        );
    }

    #[test]
    fn row_state_classifies_listening_connecting_paused_and_error() {
        let base = ForwardStatus {
            protocol: ForwardProtocol::Tcp,
            name: None,
            listen: "127.0.0.1:8080".into(),
            bound: None,
            peer: "lab".into(),
            target: "127.0.0.1:3000".into(),
            direction: Direction::Local,
            enabled: Some(true),
            error: None,
        };
        assert_eq!(ForwardRowState::of(&base), ForwardRowState::Connecting);
        assert_eq!(
            ForwardRowState::of(&ForwardStatus {
                bound: Some("127.0.0.1:8080".into()),
                ..base.clone()
            }),
            ForwardRowState::Listening
        );
        assert_eq!(
            ForwardRowState::of(&ForwardStatus {
                error: Some("address in use".into()),
                ..base.clone()
            }),
            ForwardRowState::Error
        );
        assert_eq!(
            ForwardRowState::of(&ForwardStatus {
                enabled: Some(false),
                error: Some("stale".into()),
                ..base
            }),
            ForwardRowState::Paused
        );
    }

    #[test]
    fn endpoint_labels_flip_with_direction_and_parse_defaults() {
        assert_eq!(
            endpoint_labels(Direction::Local),
            ("Listen on this device", "Target on peer")
        );
        assert_eq!(
            endpoint_labels(Direction::Remote),
            ("Listen on peer", "Target on this device")
        );
        assert!(direction_summary(Direction::Local, "Lab").contains("existing service on Lab"));
        assert!(direction_summary(Direction::Remote, "Lab").contains("new port on Lab"));
        let help = direction_help("Lab");
        assert!(help.contains("Forward: Opens a new port on this device"));
        assert!(help.contains("\nReverse: Opens a new port on Lab"));
        let (listen, target) = parse_endpoints(" 8080 ", " 3000 ", false).unwrap();
        assert_eq!(listen.to_string(), "127.0.0.1:8080");
        assert_eq!(target.to_string(), "127.0.0.1:3000");
        assert!(parse_endpoints("bad", "3000", true).is_err());
        assert!(parse_endpoints("8000-8002,9000", "3000-3002", true).is_err());
        let ports = range_search_terms("8000-8002,9000", "dev-box:3000-3002,5000");
        assert!(ports.contains("127.0.0.1:8001 dev-box:3001"));
    }

    #[test]
    fn new_rule_previews_match_saved_ports_and_never_replace_explicit_values() {
        let input = " [::1]:9000,8000-8002 ";
        let expected = "127.0.0.1:9000,8000-8002";
        assert_eq!(port_hints(input, "", true), (None, Some(expected.into())));
        assert_eq!(port_hints("", input, true), (Some(expected.into()), None));
        assert_eq!(parse_endpoints(input, "  ", true).unwrap().1.to_string(), expected);
        assert_eq!(parse_endpoints("", input, true).unwrap().0.to_string(), expected);
        assert_eq!(port_hints(input, "3000-3003", true), (None, None));
        assert_eq!(port_hints("0", "", true), (None, None));
        assert_eq!(port_hints(input, "", false), (None, None));
        assert!(parse_endpoints("", " ", true).is_err());
        assert!(parse_endpoints(input, "", false).is_err());
        assert!(parse_endpoints("", input, false).is_err());
    }

    #[test]
    fn move_helpers_preserve_non_tcp_protocol_and_detect_local_listener_conflicts() {
        assert_eq!(protocol_for_save(ForwardProtocol::Tcp, ForwardProtocol::Tcp, true), None);
        assert_eq!(
            protocol_for_save(ForwardProtocol::Udp, ForwardProtocol::Udp, true),
            Some(ForwardProtocol::Udp)
        );
        assert_eq!(
            protocol_for_save(ForwardProtocol::Both, ForwardProtocol::Both, true),
            Some(ForwardProtocol::Both)
        );
        assert_eq!(protocol_for_save(ForwardProtocol::Udp, ForwardProtocol::Udp, false), None);
        assert_eq!(
            protocol_for_save(ForwardProtocol::Tcp, ForwardProtocol::Udp, false),
            Some(ForwardProtocol::Tcp)
        );
        assert!(needs_pause_before_move(true, Direction::Local, Direction::Local));
        assert!(!needs_pause_before_move(false, Direction::Local, Direction::Local));
        assert!(!needs_pause_before_move(true, Direction::Local, Direction::Remote));
        assert!(!needs_pause_before_move(true, Direction::Remote, Direction::Local));
        assert!(!needs_pause_before_move(true, Direction::Remote, Direction::Remote));
    }
}
