//! Route identity, visible labels and expandable diagnostics shared by both pages.
use crate::components::{ButtonVariant, Icon, Ui};
use crate::settings::relays::NodeLabel;
use crate::theme::{SPACE_1, SPACE_2, TextRole, TypographyExt};
use gpui::{prelude::*, *};
use paxri_config::{Url, nodes::NodeList};
use paxri_core::connection::{ConnectionPath, EgressRoute, PathKind, PeerConnection};
use std::net::IpAddr;

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Route {
    Direct(String, Option<EgressRoute>, Option<IpAddr>),
    Relay(Url),
    Turn(Url),
    Other(PathKind, String),
}

impl Route {
    pub(crate) fn from_path(
        kind: PathKind,
        address: &str,
        details: Option<&ConnectionPath>,
    ) -> Self {
        match kind {
            PathKind::Direct => Self::Direct(
                address.to_owned(),
                details.and_then(|p| p.direct_route),
                details.and_then(|p| p.local_ip),
            ),
            PathKind::Relay => address
                .parse()
                .map(|u| Self::Relay(NodeList::Relays.key(&u)))
                .unwrap_or_else(|_| Self::Other(kind, address.to_owned())),
            PathKind::Turn if let Some(url) = details.and_then(|p| p.turn_url.as_ref()) => {
                Self::Turn(NodeList::Turn.key(url))
            }
            _ => Self::Other(kind, address.to_owned()),
        }
    }

    pub(crate) fn selected(conn: &PeerConnection) -> (Self, &str) {
        if let Some(p) = conn.path_candidates.iter().find(|p| p.selected) {
            (Self::from_path(p.kind, &p.address, Some(p)), &p.address)
        } else {
            let address = conn.address.as_deref().unwrap_or_default();
            (Self::from_path(conn.path, address, None), address)
        }
    }

    fn labels(&self) -> (&'static str, String, Option<&'static str>) {
        match self {
            Self::Direct(address, ..) => ("Direct UDP", address.clone(), None),
            Self::Relay(url) => (
                "iroh Relay",
                url[url::Position::BeforeHost..url::Position::AfterPort].to_owned(),
                None,
            ),
            Self::Turn(url) => {
                let label = NodeLabel::new(url);
                ("TURN", label.title, label.transport)
            }
            Self::Other(PathKind::Turn, _) => ("TURN", "Local server unavailable".into(), None),
            Self::Other(kind, address) => (kind.label(), address.clone(), None),
        }
    }

    pub(crate) fn heading(&self, ui: Ui) -> Div {
        let (kind, endpoint, transport) = self.labels();
        div()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(SPACE_2)
            .gap_y(SPACE_1)
            .child(div().text_role(TextRole::Label).child(kind))
            .when(!endpoint.is_empty(), |row| {
                row.child(ui.muted(endpoint).min_w_0().max_w_full().truncate())
            })
            .when_some(transport, |row, transport| {
                row.child(
                    ui.caption(transport)
                        .flex_none()
                        .px(SPACE_1)
                        .rounded_sm()
                        .bg(rgb(ui.colors.secondary.background))
                        .text_color(rgb(ui.colors.secondary.foreground)),
                )
            })
    }

    pub(crate) fn fields(&self) -> Vec<(String, String)> {
        let mut fields = Vec::new();
        match self {
            Self::Direct(address, egress, local) => {
                if !address.is_empty() {
                    fields.push(("Peer address".into(), address.clone()));
                }
                if let Some(egress) = egress {
                    let route = match egress {
                        EgressRoute::System => "System",
                        EgressRoute::Bypass => "Bypass",
                    };
                    fields.push(("Local route".into(), route.into()));
                }
                if let Some(local) = local {
                    fields.push(("Local IP".into(), local.to_string()));
                }
            }
            Self::Relay(url) => fields.push(("Relay URL".into(), url.to_string())),
            Self::Turn(url) => fields.push(("Local TURN server".into(), url.to_string())),
            _ => {}
        }
        fields
    }

    pub(crate) fn remote_allocation<'a>(&self, address: &'a str) -> Option<&'a str> {
        match self {
            Self::Turn(_) | Self::Other(PathKind::Turn, _) if !address.is_empty() => Some(address),
            _ => None,
        }
    }
}

#[derive(IntoElement)]
pub(crate) struct RouteDetails {
    pub id: SharedString,
    pub header: Div,
    pub fields: Vec<(String, String)>,
}

impl RenderOnce for RouteDetails {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        if self.fields.is_empty() {
            return self.header;
        }
        let ui = Ui::new(window, cx);
        let expanded = window.use_keyed_state(self.id.clone(), cx, |_, _| false);
        let open = *expanded.read(cx);
        let toggle = ui
            .button(ButtonVariant::Ghost, "route-details", self.header.flex_1())
            .row()
            .disclosure(open)
            .aria_expanded(open)
            .on_click(move |_, _, cx| {
                expanded.update(cx, |open, cx| {
                    *open = !*open;
                    cx.notify();
                })
            });
        let mut block = div()
            .id(self.id)
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(toggle);
        if open {
            for (i, (label, value)) in self.fields.into_iter().enumerate() {
                let text = div().text_role(TextRole::Label).child(value.clone());
                let copy = ui
                    .icon_button(
                        ButtonVariant::Ghost,
                        ("copy-route-value", i),
                        Icon::Copy,
                        format!("Copy {label}"),
                    )
                    .aria_label(format!("Copy {label}"))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(value.clone()))
                    });
                block = block.child(
                    div()
                        .min_w_0()
                        .px(SPACE_2)
                        .flex()
                        .gap(SPACE_2)
                        .items_center()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .child(ui.caption(label))
                                .child(text),
                        )
                        .child(copy),
                );
            }
        }
        div().min_w_0().child(block)
    }
}

#[cfg(test)]
mod tests {
    use super::Route;
    use paxri_core::connection::{PathKind, PeerConnection};
    use serde_json::json;

    #[test]
    fn selected_carrier_names_the_route_and_allocations_only_appear_in_details() {
        let remote = "192.0.2.10:50000";
        let mut connection: PeerConnection = serde_json::from_value(json!({
            "protocol":"Shared connection", "path":"turn", "address":remote,
            "path_candidates":[
                {"kind":"relay","address":"https://relay.test/","rtt_ms":80,"selected":false},
                {"kind":"turn","address":remote,"turn_url":"turns:turn.example:443?transport=tcp",
                 "rtt_ms":40,"selected":true}
            ]
        }))
        .unwrap();
        let (route, address) = Route::selected(&connection);
        assert_eq!(
            route.labels(),
            ("TURN", "turn.example:443".into(), Some("TLS"))
        );
        assert_eq!(route.remote_allocation(address), Some(remote));
        connection.path_candidates.clear();
        let (route, address) = Route::selected(&connection);
        assert_eq!(
            route.labels(),
            ("TURN", "Local server unavailable".into(), None)
        );
        assert_eq!(route.remote_allocation(address), Some(remote));
    }

    #[test]
    fn relay_name_uses_the_authority_and_keeps_the_full_url_for_copying() {
        let route = Route::from_path(PathKind::Relay, "https://relay.example.:8443/custom", None);
        assert_eq!(
            route.labels(),
            ("iroh Relay", "relay.example:8443".into(), None)
        );
        assert_eq!(
            route.fields(),
            [(
                "Relay URL".into(),
                "https://relay.example:8443/custom".into()
            )]
        );
    }
}
