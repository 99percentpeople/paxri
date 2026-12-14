//! The TOML uses device aliases. Runtime access checks always use authenticated endpoint IDs.
use crate::Config;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// Older builds wrote a separate Termux grant, including false in custom device tables.
// Accept that boolean without storing it in the policy or relaxing unknown-key validation.
fn discard_termux<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(), D::Error> {
    bool::deserialize(d).map(drop)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Permissions {
    pub commands: bool,
    // Older Android profiles may have copied commands=true while editing forwarding.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub android_shell: bool,
    #[serde(rename = "termux", skip_serializing, deserialize_with = "discard_termux")]
    _termux: (),
    pub port_forwarding: bool,
}

impl Default for Permissions {
    fn default() -> Self {
        Self {
            commands: true,
            android_shell: false,
            _termux: (),
            port_forwarding: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overrides {
    pub commands: Option<bool>,
    pub android_shell: Option<bool>,
    #[serde(rename = "termux", skip_serializing, deserialize_with = "discard_termux")]
    _termux: (),
    pub port_forwarding: Option<bool>,
}

impl Overrides {
    pub fn resolve(self, global: Permissions) -> Permissions {
        Permissions {
            android_shell: self.android_shell.unwrap_or(global.android_shell),
            _termux: (),
            commands: self.commands.unwrap_or(global.commands),
            port_forwarding: self.port_forwarding.unwrap_or(global.port_forwarding),
        }
    }
}

/// Local IPC snapshot. An absent device follows the global policy.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Policy {
    pub global: Permissions,
    pub devices: BTreeMap<String, Permissions>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub device: Option<String>,
    pub setting: Setting,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    Commands(bool),
    AndroidShell(bool),
    PortForwarding(bool),
    Inherit(bool),
}

impl Config {
    pub fn policy(&self) -> Policy {
        let devices = self
            .peers
            .values()
            .filter_map(|peer| {
                Some((
                    peer.endpoint_id.to_ascii_lowercase(),
                    peer.permissions?.resolve(self.permissions),
                ))
            })
            .collect();
        Policy {
            global: self.permissions,
            devices,
        }
    }

    fn permissions_for(&self, id: &str) -> Option<Permissions> {
        self.peers
            .values()
            .find(|p| p.endpoint_id.eq_ignore_ascii_case(id))
            .map(|p| p.permissions.unwrap_or_default().resolve(self.permissions))
    }

    pub fn allows_commands(&self, id: &str) -> bool {
        self.permissions_for(id).is_some_and(|p| p.commands)
    }

    pub fn allows_android_shell(&self, id: &str) -> bool {
        self.permissions_for(id).is_some_and(|p| p.android_shell)
    }

    pub fn allows_forwarding(&self, id: &str) -> bool {
        self.permissions_for(id).is_some_and(|p| p.port_forwarding)
    }
}
