//! Android addresses peers by endpoint ID. The on-disk profile retains desktop aliases.
use std::{collections::BTreeMap, fs, path::Path, sync::Mutex};

use anyhow::{Context, Result, ensure};
use paxri_config::{
    Config, DeviceCapabilities, DevicePlatform, PendingUnpair, file, gui::GuiChange,
};
use paxri_native::{EndpointTicket, gateway::{pairing::matches_pairing_generation, peer_ticket}};
use serde::{Deserialize, Serialize};
use toml_edit::{DocumentMut, Item, TableLike, ser::ValueSerializer};

pub(crate) const CONFIG_FILE: &str = "node.toml";

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Peer {
    pub name: String,
    #[serde(default)]
    pub platform: DevicePlatform,
    pub capabilities: Option<DeviceCapabilities>,
    pub last_status_change_ms: Option<i64>,
    pub(crate) ticket: EndpointTicket,
    pub(crate) generation: Option<String>,
    #[serde(skip)]
    pub(crate) conflicting_generations: bool,
}

impl Peer {
    pub(crate) fn can_unpair(&self, generation: Option<&str>, initiated_locally: bool) -> bool {
        (initiated_locally || !self.conflicting_generations)
            && matches_pairing_generation(generation, [self.generation.as_deref()])
    }
}

pub type Peers = BTreeMap<String, Peer>;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub(crate) struct SavedDevices {
    #[serde(default)]
    pub pending_unpairs: BTreeMap<String, PendingUnpair>,
    // Earlier Android releases used endpoint IDs as top-level JSON keys.
    #[serde(flatten)]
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

#[derive(Default, Deserialize)]
pub(crate) struct LegacyPreferences {
    pub device_name: Option<String>,
    pub zoom: Option<f32>,
}

pub(crate) fn load(dir: &Path, preferences: Option<&LegacyPreferences>) -> Result<Config> {
    // UI attachment and service startup may overlap in a single Android process.
    static MIGRATION: Mutex<()> = Mutex::new(());
    let _guard = MIGRATION.lock().unwrap();
    let path = dir.join(CONFIG_FILE);
    let legacy_gui = dir.join("gui.toml");
    if !path.try_exists()? && legacy_gui.try_exists()? {
        fs::rename(legacy_gui, &path)?;
    }
    let font_path = dir.join("terminal-font-size");
    let font_size = match fs::read_to_string(&font_path) {
        Ok(text) => text
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| paxri_config::gui::TerminalAppearance::FONT_SIZES.contains(v)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let legacy_path = dir.join("peers.json");
    let legacy = match fs::read(&legacy_path) {
        Ok(bytes) => Some(
            serde_json::from_slice::<SavedDevices>(&bytes).context("Reading legacy peers.json")?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let config = file::edit_node(&path, |doc, config| {
        if config.device_name.is_none()
            && let Some(name) = preferences
                .and_then(|p| p.device_name.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            file::edit_device_name(doc, Some(name));
        }
        if config.gui.terminal.font_size.is_none() && font_size.is_some() {
            file::edit_gui(doc, GuiChange::FontSize(font_size))?;
        }
        if config.gui.terminal.zoom.is_none()
            && let Some(zoom) = preferences.and_then(|p| p.zoom)
        {
            file::edit_gui(doc, GuiChange::Zoom(Some(zoom)))?;
        }
        if config.gui.keybar.is_none() {
            file::edit_gui(doc, GuiChange::Keybar(Default::default()))?;
        }
        let native = file::subtable(doc.as_table_mut(), "native")?;
        if !native.contains_key("upnp") {
            native.insert("upnp", toml_edit::value(false));
        }
        let deadline_ms = paxri_native::gateway::unpair::new_deadline_ms();
        file::initialize_unpair_deadlines(doc, deadline_ms)?;
        let Some(legacy) = &legacy else {
            return Ok(());
        };
        let old = SavedDevices::read(config)?;
        let mut next = old.clone();
        for (id, peer) in &legacy.peers {
            ensure!(
                peer.ticket.endpoint_addr().id.to_string() == *id,
                "Legacy ticket does not match {id}"
            );
            if !old.peers.contains_key(id) && !old.pending_unpairs.contains_key(id) {
                next.peers.insert(id.clone(), peer.clone());
            }
        }
        for (id, notice) in &legacy.pending_unpairs {
            let ticket: EndpointTicket = notice
                .ticket
                .parse()
                .context("Invalid pending unpair ticket")?;
            ensure!(
                ticket.endpoint_addr().id.to_string() == *id,
                "Legacy unpair ticket does not match {id}"
            );
            if !old.peers.contains_key(id) && !old.pending_unpairs.contains_key(id) {
                let mut notice = notice.clone();
                notice.expires_at_ms.get_or_insert(deadline_ms);
                next.pending_unpairs.insert(id.clone(), notice);
            }
        }
        edit_devices(doc, config, &old, &next)
    })?;
    if font_path.try_exists()? {
        fs::remove_file(font_path)?;
    }
    if legacy.is_some() {
        fs::remove_file(legacy_path).context("Removing migrated peers.json")?;
    }
    Ok(config)
}
