//! Route identity, visible labels and expandable diagnostics shared by both pages.
use crate::settings::relays::NodeLabel;
use gpui::{prelude::*, *};
use paxri_config::{Url, nodes::NodeList};
use paxri_core::connection::{ConnectionPath, EgressRoute, PathKind, PeerConnection};
use paxri_ui::components::{Button, ButtonVariant, Icon, Ui};
use paxri_ui::theme::{BADGE_RADIUS, TextRole, TypographyExt};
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

    pub(crate) fn labels(&self) -> (&'static str, String, Option<&'static str>) {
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

    pub(crate) fn tag(&self) -> String {
        let (kind, _, transport) = self.labels();
        match transport {
            Some(carrier) => format!("{kind} {carrier}"),
            None => kind.to_owned(),
        }
    }

    pub(crate) fn badge(&self, ui: Ui) -> Div {
        let dot = match self {
            Self::Other(PathKind::Turn, _) => rgb(ui.colors.warning),
            Self::Other(PathKind::Selecting, _) => rgb(ui.colors.muted_foreground),
            _ => rgb(ui.colors.success),
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.))
            .rounded(BADGE_RADIUS)
            .bg(rgb(ui.colors.accent.background))
            .px(px(6.))
            .py(px(1.))
            .text_role(TextRole::Badge)
            .child(div().size(px(5.)).rounded_full().bg(dot))
            .child(self.tag())
    }

    pub(crate) fn summary(&self) -> String {
        let (kind, endpoint, transport) = self.labels();
        [
            Some(kind),
            (!endpoint.is_empty()).then_some(endpoint.as_str()),
            transport,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("  ")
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

pub(crate) fn copy_address(
    ui: Ui,
    id: impl Into<ElementId>,
    label: &str,
    value: String,
) -> Button {
    ui.icon_button(
        ButtonVariant::Ghost,
        id,
        Icon::Copy,
        format!("Copy {label}"),
    )
    .aria_label(format!("Copy {label}"))
    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(value.clone())))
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
        assert_eq!(route.summary(), "TURN  turn.example:443  TLS");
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
        assert_eq!(route.summary(), "iroh Relay  relay.example:8443");
        assert_eq!(
            route.fields(),
            [(
                "Relay URL".into(),
                "https://relay.example:8443/custom".into()
            )]
        );
    }
}
