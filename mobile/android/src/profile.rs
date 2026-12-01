//! Android addresses peers by endpoint ID. The on-disk profile retains desktop aliases.
use std::{collections::BTreeMap, path::Path};

use anyhow::{Result, ensure};
use paxri_config::{
    Config, DeviceCapabilities, DevicePlatform, PendingUnpair, file, gui::GuiChange,
};
use paxri_native::{EndpointTicket, gateway::{pairing::matches_pairing_generation, peer_ticket}};
use serde::Serialize;
use toml_edit::{DocumentMut, Item, TableLike, ser::ValueSerializer};

pub(crate) const CONFIG_FILE: &str = "node.toml";

#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub name: String,
    pub platform: DevicePlatform,
    pub capabilities: Option<DeviceCapabilities>,
    pub last_status_change_ms: Option<i64>,
    pub(crate) ticket: EndpointTicket,
    pub(crate) generation: Option<String>,
    pub(crate) conflicting_generations: bool,
}

impl Peer {
    pub(crate) fn can_unpair(&self, generation: Option<&str>, initiated_locally: bool) -> bool {
        (initiated_locally || !self.conflicting_generations)
            && matches_pairing_generation(generation, [self.generation.as_deref()])
    }
}

pub type Peers = BTreeMap<String, Peer>;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SavedDevices {
    pub pending_unpairs: BTreeMap<String, PendingUnpair>,
    pub peers: Peers,
}

impl SavedDevices {
    pub(crate) fn read(config: &Config) -> Result<Self> {
        let mut peers = Peers::new();
        for (alias, record) in &config.peers {
            let ticket = peer_ticket(alias, record)?;
            let id = ticket.endpoint_addr().id.to_string();
            if let Some(previous) = peers.get_mut(&id) {
                if let Some(generation) = &record.pairing_id {
                    let recorded = previous
                        .generation
                        .get_or_insert_with(|| generation.clone());
                    previous.conflicting_generations |= recorded != generation;
                }
                continue;
            }
            peers.insert(
                id,
                Peer {
                    name: record.device_name.clone().unwrap_or_else(|| alias.clone()),
                    platform: record.platform.unwrap_or_default(),
                    capabilities: record.capabilities,
                    last_status_change_ms: record.last_status_change_ms,
                    ticket,
                    generation: record.pairing_id.clone(),
                    conflicting_generations: false,
                },
            );
        }
        Ok(Self {
            peers,
            pending_unpairs: config.pending_unpairs.clone(),
        })
    }
}

/// The transport and session UI share endpoint-ID keys even for a profile with named aliases.
pub(crate) fn for_transport(mut config: Config) -> Config {
    for rule in config.forwards.values_mut() {
        rule.peer = config.peers[&rule.peer].endpoint_id.to_ascii_lowercase();
    }
    for (_, record) in std::mem::take(&mut config.peers) {
        config
            .peers
            .entry(record.endpoint_id.to_ascii_lowercase())
            .or_insert(record);
    }
    config
}

fn field<T: Serialize + PartialEq>(
    table: &mut dyn TableLike,
    key: &str,
    before: Option<&T>,
    after: Option<&T>,
) -> Result<()> {
    if before != after {
        if let Some(after) = after {
            let mut value = after.serialize(ValueSerializer::new())?;
            if let Some(old) = table.get(key).and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            table.insert(key, Item::Value(value));
        } else {
            table.remove(key);
        }
    }
    Ok(())
}

fn edit_devices(
    doc: &mut DocumentMut,
    config: &Config,
    old: &SavedDevices,
    next: &SavedDevices,
) -> Result<()> {
    let removed: std::collections::BTreeSet<_> = config
        .peers
        .iter()
        .filter(|(_, record)| {
            !next
                .peers
                .contains_key(&record.endpoint_id.to_ascii_lowercase())
        })
        .map(|(alias, _)| alias.as_str())
        .collect();
    let forwards = config
        .forwards
        .iter()
        .filter(|(_, rule)| removed.contains(rule.peer.as_str()))
        .map(|(key, _)| key.as_str());
    file::remove_peers(doc, removed.iter().copied(), forwards)?;
    for (id, peer) in &next.peers {
        let previous = old.peers.get(id);
        if previous == Some(peer) {
            continue;
        }
        let mut aliases: Vec<_> = config
            .peers
            .iter()
            .filter(|(_, r)| r.endpoint_id.eq_ignore_ascii_case(id))
            .map(|(alias, _)| alias.clone())
            .collect();
        let peers = file::subtable(doc.as_table_mut(), "peers")?;
        if aliases.is_empty() {
            let mut alias = id.clone();
            for suffix in 2.. {
                if !peers.contains_key(&alias) {
                    break;
                }
                alias = format!("{id}-{suffix}");
            }
            aliases.push(alias);
        }
        for alias in aliases {
            let table = file::subtable(peers, &alias)?;
            if previous.is_none() {
                table.insert("endpoint_id", toml_edit::value(id));
            }
            field(
                table,
                "ticket",
                previous.map(|p| &p.ticket),
                Some(&peer.ticket),
            )?;
            field(
                table,
                "device_name",
                previous.map(|p| &p.name),
                Some(&peer.name),
            )?;
            field(
                table,
                "platform",
                previous.map(|p| &p.platform),
                Some(&peer.platform),
            )?;
            field(
                table,
                "capabilities",
                previous.and_then(|p| p.capabilities.as_ref()),
                peer.capabilities.as_ref(),
            )?;
            field(
                table,
                "last_status_change_ms",
                previous.and_then(|p| p.last_status_change_ms.as_ref()),
                peer.last_status_change_ms.as_ref(),
            )?;
            field(
                table,
                "pairing_id",
                previous.and_then(|p| p.generation.as_ref()),
                peer.generation.as_ref(),
            )?;
        }
    }
    for id in old
        .pending_unpairs
        .keys()
        .filter(|id| !next.pending_unpairs.contains_key(*id))
    {
        file::clear_pending(doc, id);
    }
    for (id, notice) in &next.pending_unpairs {
        if old.pending_unpairs.get(id) != Some(notice) {
            file::edit_pending(doc, id, notice)?;
        }
    }
    Ok(())
}

pub(crate) fn save(path: &Path, expected: &SavedDevices, next: &SavedDevices) -> Result<Config> {
    file::edit_node(path, |doc, config| {
        let current = SavedDevices::read(config)?;
        ensure!(
            &current == expected,
            "Paired devices changed on disk. Restart the gateway before saving."
        );
        edit_devices(doc, config, expected, next)
    })
}

pub(crate) fn load(dir: &Path) -> Result<Config> {
    file::edit_node(&dir.join(CONFIG_FILE), |doc, config| {
        if config.gui.keybar.is_none() {
            file::edit_gui(doc, GuiChange::Keybar(Default::default()))?;
        }
        let native = file::subtable(doc.as_table_mut(), "native")?;
        if !native.contains_key("upnp") {
            native.insert("upnp", toml_edit::value(false));
        }
        Ok(())
    })
}
