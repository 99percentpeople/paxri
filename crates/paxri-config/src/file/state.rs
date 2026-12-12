//! Persist observations separately from the user-edited profile. An observation can only
//! decorate an existing grant for the same endpoint and pairing generation.
pub(super) mod db;
use super::{replace, sync_directory, with_lock};
use crate::{Config, Peer, PendingUnpair};
use anyhow::{Context, Result};
use db::Database;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};
use toml_edit::{DocumentMut, Item, Key, TableLike, Value};

const OBSERVED: &[&str] = &[
    "ticket",
    "device_name",
    "platform",
    "capabilities",
    "last_status_change_ms",
];

#[derive(Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct State {
    local_address: Option<String>,
    peers: BTreeMap<String, ObservedPeer>,
    pending_unpairs: BTreeMap<String, PendingUnpair>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct ObservedPeer {
    #[serde(flatten)]
    record: Peer,
    // Discard learned addressing when the user explicitly changes the bootstrap ticket.
    #[serde(skip_serializing_if = "Option::is_none")]
    bootstrap: Option<String>,
}

type Grant = (String, Option<String>);

// The pending edit contains only changed rows. The main tables retain the last committed state.
#[derive(Serialize, Deserialize)]
struct Changes {
    // A profile edit can seed a new hint. An absent value keeps the current sockets.
    local_address: Option<String>,
    peers: BTreeMap<String, Option<ObservedPeer>>,
    pending_unpairs: BTreeMap<String, Option<PendingUnpair>>,
}

fn changed_rows<T: Clone + PartialEq>(
    before: &BTreeMap<String, T>,
    after: &BTreeMap<String, T>,
) -> BTreeMap<String, Option<T>> {
    let mut changes = BTreeMap::new();
    for key in before.keys().filter(|k| !after.contains_key(*k)) {
        changes.insert(key.clone(), None);
    }
    for (key, value) in after {
        if before.get(key) != Some(value) {
            changes.insert(key.clone(), Some(value.clone()));
        }
    }
    changes
}

impl Changes {
    fn between(before: &State, after: &State) -> Self {
        Self {
            local_address: after
                .local_address
                .as_ref()
                .filter(|address| before.local_address.as_ref() != Some(address))
                .cloned(),
            peers: changed_rows(&before.peers, &after.peers),
            pending_unpairs: changed_rows(&before.pending_unpairs, &after.pending_unpairs),
        }
    }
}

fn peer_table<'a>(doc: &'a DocumentMut, alias: &str) -> Option<&'a dyn TableLike> {
    doc.get("peers")?.get(alias)?.as_table_like()
}

fn grant(doc: &DocumentMut, alias: &str) -> Option<Grant> {
    let peer = peer_table(doc, alias)?;
    Some((
        peer.get("endpoint_id")?.as_str()?.to_ascii_lowercase(),
        peer.get("pairing_id")
            .and_then(Item::as_str)
            .map(str::to_owned),
    ))
}

// For every affected identity record all of its aliases, including the empty set for a
// revocation. Restoring that identity under another name must also supersede a staged edit.
type Grants = BTreeMap<String, BTreeMap<String, Option<String>>>;

fn grants_by_id(doc: &DocumentMut) -> Grants {
    let mut grants = Grants::new();
    if let Some(peers) = doc.get("peers").and_then(Item::as_table_like) {
        for (alias, _) in peers.iter() {
            if let Some((id, generation)) = grant(doc, alias) {
                grants
                    .entry(id)
                    .or_default()
                    .insert(alias.to_owned(), generation);
            }
        }
    }
    grants
}

fn changed_grants(before: &DocumentMut, after: &DocumentMut) -> Grants {
    changed_rows(&grants_by_id(before), &grants_by_id(after))
        .into_iter()
        .map(|(id, grants)| (id, grants.unwrap_or_default()))
        .collect()
}

fn grants_match(doc: &DocumentMut, targets: &Grants) -> bool {
    let current = grants_by_id(doc);
    targets.iter().all(|(id, expected)| {
        current
            .get(id)
            .map_or_else(|| expected.is_empty(), |grants| grants == expected)
    })
}

fn overlay(mut doc: DocumentMut, state: &State) -> Result<DocumentMut> {
    if !state.pending_unpairs.is_empty() {
        let notices = toml_edit::ser::to_document(&state.pending_unpairs)?.into_table();
        doc.insert("pending_unpairs", Item::Table(notices));
    }
    if let Some(peers) = doc.get_mut("peers").and_then(Item::as_table_like_mut) {
        for (alias, item) in peers.iter_mut() {
            let peer = item.as_table_like_mut().context("invalid peer table")?;
            let Some(id) = peer.get("endpoint_id").and_then(Item::as_str) else {
                continue;
            };
            let generation = peer.get("pairing_id").and_then(Item::as_str);
            let matches = |cached: &ObservedPeer| {
                id.eq_ignore_ascii_case(&cached.record.endpoint_id)
                    && generation == cached.record.pairing_id.as_deref()
            };
            // Renaming an alias keeps its last reachable address and offline history.
            let Some(cached) = state
                .peers
                .get(alias.get())
                .filter(|p| matches(p))
                .or_else(|| state.peers.values().find(|p| matches(p)))
            else {
                continue;
            };
            let same_bootstrap =
                cached.bootstrap.as_deref() == peer.get("ticket").and_then(Item::as_str);
            let mut fields = toml_edit::ser::to_document(&cached.record)?;
            for &key in OBSERVED {
                if let Some(observation) = fields.remove(key)
                    && (key != "ticket" || same_bootstrap)
                {
                    peer.insert(key, observation);
                }
            }
        }
    }
    Ok(doc)
}

/// An explicitly configured ticket is a bootstrap address. Remember fresher addresses
/// in state without changing that setting. Previously paired records had a generated ticket.
fn bootstrap_ticket<'a>(
    original: &'a DocumentMut,
    alias: &str,
    id: &str,
) -> Option<(&'a Key, &'a Value)> {
    let table = peer_table(original, alias)?;
    if !table.get("endpoint_id")?.as_str()?.eq_ignore_ascii_case(id)
        || (table.contains_key("pairing_id") && table.contains_key("last_status_change_ms"))
    {
        return None;
    }
    let (key, item) = table.get_key_value("ticket")?;
    Some((key, item.as_value()?))
}

fn separate(doc: &mut DocumentMut, original: &DocumentMut, config: Config) -> Result<State> {
    let mut state = State {
        pending_unpairs: config.pending_unpairs,
        ..Default::default()
    };
    doc.remove("pending_unpairs");
    for (alias, mut record) in config.peers {
        // Access policy belongs only to the profile, never to learned peer state.
        record.permissions = None;
        let item = &mut doc["peers"][&alias];
        let peer = item.as_table_like_mut().context("invalid peer table")?;
        let bootstrap = bootstrap_ticket(original, &alias, &record.endpoint_id);
        let mut has_observation = false;
        for &key in OBSERVED {
            if key != "ticket" || bootstrap.is_none() {
                has_observation |= peer.remove(key).is_some();
            }
        }
        if let Some((key, seed)) = bootstrap {
            if record.ticket.as_deref() == seed.as_str() {
                record.ticket = None;
            }
            has_observation |= record.ticket.is_some();
            // Writers may have replaced the key as well as its value. Restore both in place
            // to keep the original quotes, comments, whitespace and key order in config.toml.
            match item {
                Item::Table(table) => {
                    table.insert_formatted(key, Item::Value(seed.clone()));
                }
                Item::Value(Value::InlineTable(table)) => {
                    table.insert_formatted(key, seed.clone());
                }
                _ => anyhow::bail!("invalid peer table"),
            }
        }
        if has_observation {
            let bootstrap = bootstrap
                .and_then(|(_, seed)| seed.as_str())
                .map(str::to_owned);
            state
                .peers
                .insert(alias, ObservedPeer { record, bootstrap });
        }
    }
    Ok(state)
}

pub(super) fn parse_settings(text: &str) -> Result<Config> {
    // An offline client can read its preferences before the gateway upgrades the profile.
    if text.contains("pairing_code") {
        let mut doc: DocumentMut = text.parse()?;
        doc.remove("pairing_code");
        doc.remove("pairing_code_expires_at_ms");
        return crate::parse(&doc.to_string()).map_err(anyhow::Error::msg);
    }
    crate::parse(text).map_err(anyhow::Error::msg)
}

pub(super) struct Profile {
    db: Database,
    original: DocumentMut,
    state: State,
    old_address: Option<String>,
    pub text: String,
}

impl Profile {
    pub fn load(path: &Path, raw: &str) -> Result<Self> {
        let original: DocumentMut = raw.parse()?;
        let mut effective = original.clone();
        // Keep only the addressing part of a previous build's invite as a UDP port hint.
        let old_address = effective.remove("pairing_code").and_then(|item| {
            let (ticket, _) = item.as_str()?.strip_prefix("paxri1.")?.split_once('.')?;
            Some(ticket.to_owned())
        });
        effective.remove("pairing_code_expires_at_ms");
        let db = Database::open(path, &original)?;
        let state = db.read()?;
        let text = overlay(effective, &state)?.to_string();
        Ok(Self {
            db,
            original,
            state,
            old_address,
            text,
        })
    }

    pub fn save(&mut self, path: &Path, disk: Option<&str>, proposed: &str) -> Result<String> {
        let config = crate::parse(proposed).map_err(anyhow::Error::msg)?;
        let mut doc: DocumentMut = proposed.parse()?;
        let mut state = separate(&mut doc, &self.original, config)?;
        state.local_address = self
            .state
            .local_address
            .clone()
            .or_else(|| self.old_address.take());
        let static_text = doc.to_string();
        // Rendering TOML can normalize CRLF or a missing final newline. Leave the raw file
        // alone whenever the edited document renders exactly like the original document.
        let settings_changed =
            disk.is_none_or(|raw| raw != static_text && self.original.to_string() != static_text);
        let state_changed = state != self.state;
        let effective = overlay(doc.clone(), &state)?.to_string();
        if state_changed {
            let changes = Changes::between(&self.state, &state);
            if settings_changed {
                self.db
                    .stage(&changed_grants(&self.original, &doc), &changes)?;
                if let Err(error) = replace(path, static_text.as_bytes()) {
                    let _ = self.db.discard();
                    return Err(error);
                }
                // The grant is committed. If publishing the rows fails, the staged edit
                // is durable and the next opener finishes it before reading any state.
                if sync_directory(path).is_ok() {
                    let _ = self.db.save(&changes, true);
                }
            } else {
                self.db.save(&changes, false)?;
            }
        } else if settings_changed {
            replace(path, static_text.as_bytes())?;
            sync_directory(path)?;
        }
        Ok(effective)
    }
}

pub struct InvitationRecord {
    pub ticket: String,
    pub nonce: String,
    pub expires_at_ms: i64,
}

fn invitation_store<T>(path: &Path, work: impl FnOnce(&Database) -> Result<T>) -> Result<T> {
    with_lock(path, false, |path| {
        let doc = fs::read_to_string(path)?.parse()?;
        let db = Database::open(path, &doc)?;
        db.ensure_invitations()?;
        work(&db)
    })
}

pub fn saved_invitation(path: &Path) -> Result<Option<InvitationRecord>> {
    invitation_store(path, Database::invitation)
}

pub fn save_invitation(path: &Path, record: &InvitationRecord) -> Result<()> {
    invitation_store(path, |db| db.save_invitation(record))
}

pub fn local_address_hint(path: &Path) -> Result<Option<String>> {
    with_lock(path, false, |path| {
        let doc = fs::read_to_string(path)?.parse()?;
        Database::open(path, &doc)?.local_address()
    })
}

pub fn save_local_address_hint(path: &Path, address: String) -> Result<()> {
    with_lock(path, false, |path| {
        let doc = fs::read_to_string(path)?.parse()?;
        Database::open(path, &doc)?.save_address(&address)
    })
}

#[cfg(test)]
mod tests;
