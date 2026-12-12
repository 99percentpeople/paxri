//! One SQLite database per directory. Rows belong to the canonical profile's filename.
use super::super::{inherit_profile_owner, read_optional};
use super::{Changes, Grant, Grants, ObservedPeer, State, grant, grants_match, sync_directory};
use crate::{Peer, PendingUnpair};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path, time::Duration};
use tempfile::NamedTempFile;
use toml_edit::DocumentMut;

const APPLICATION_ID: i64 = 0x50585249; // PXRI
const VERSION: i64 = 1;

const SCHEMA: &str = "
CREATE TABLE local_transport (
    profile BLOB PRIMARY KEY,
    local_address TEXT,
    cleanup_legacy INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE peer_state (
    profile BLOB NOT NULL, alias TEXT NOT NULL, endpoint_id TEXT NOT NULL,
    pairing_id TEXT, ticket TEXT, bootstrap TEXT, device_name TEXT, platform TEXT,
    capabilities TEXT, last_status_change_ms INTEGER,
    PRIMARY KEY (profile, alias)
) WITHOUT ROWID;
CREATE TABLE pending_unpairs (
    profile BLOB NOT NULL, endpoint_id TEXT NOT NULL, name TEXT NOT NULL, ticket TEXT NOT NULL,
    request_id TEXT NOT NULL, pairing_id TEXT, expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (profile, endpoint_id)
) WITHOUT ROWID;
CREATE TABLE profile_edits (
    profile BLOB PRIMARY KEY, target_grants TEXT NOT NULL, changes TEXT NOT NULL
) WITHOUT ROWID;";

pub(super) struct Database {
    conn: Connection,
    profile: Vec<u8>,
}

fn schema_version(conn: &Connection) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT application_id, user_version FROM pragma_application_id, pragma_user_version",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

fn initialize_schema(conn: &mut Connection) -> Result<()> {
    if schema_version(conn)? == (APPLICATION_ID, VERSION) {
        return Ok(());
    }
    // A different profile can open the same new database under a different file lock.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    match schema_version(&tx)? {
        (APPLICATION_ID, VERSION) => {}
        (0, 0) => {
            let used: bool =
                tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                    r.get(0)
                })?;
            ensure!(!used, "state.db already contains an unrelated database");
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
        }
        (APPLICATION_ID, version) => anyhow::bail!("Unsupported state.db version {version}"),
        _ => anyhow::bail!("state.db belongs to another application"),
    }
    tx.commit()?;
    Ok(())
}

pub(in crate::file) fn connect(path: &Path) -> Result<Connection> {
    let dir = path.parent().context("missing profile directory")?;
    let db_path = dir.join("state.db");
    if !db_path.try_exists()? {
        // Publish a private, correctly owned inode even when two profiles start together.
        let tmp = NamedTempFile::new_in(dir)?;
        inherit_profile_owner(tmp.as_file(), fs::metadata(path).ok().as_ref())?;
        if let Err(error) = tmp.persist_noclobber(&db_path)
            && error.error.kind() != ErrorKind::AlreadyExists
        {
            return Err(error.error.into());
        }
    }
    let mut conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .with_context(|| format!("open {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "synchronous", "EXTRA")?;
    initialize_schema(&mut conn)
        .with_context(|| format!("initialize {}", db_path.display()))?;
    Ok(conn)
}

impl Database {
    // The caller holds the profile's existing file lock through recovery and subsequent edits.
    pub fn open(path: &Path, doc: &DocumentMut) -> Result<Self> {
        // An invalid hand edit cannot decide whether a staged revocation was committed.
        super::parse_settings(&doc.to_string())?;
        let conn = connect(path)?;
        let mut db = Self {
            conn,
            profile: path
                .file_name()
                .context("missing profile filename")?
                .as_encoded_bytes()
                .to_vec(),
        };
        db.initialize_profile(path, doc)?;
        db.recover(path, doc)?;
        Ok(db)
    }

    fn initialize_profile(&mut self, path: &Path, doc: &DocumentMut) -> Result<()> {
        let cleanup: Option<bool> = self
            .conn
            .query_row(
                "SELECT cleanup_legacy FROM local_transport WHERE profile=?1",
                [&self.profile],
                |r| r.get(0),
            )
            .optional()?;
        let legacy_file = path.with_added_extension("state.json");
        let legacy_journal = path.with_added_extension("state.pending");
        let cleanup = match cleanup {
            Some(flag) => flag,
            None => {
                // Respect the commit point of an interrupted write from the JSON implementation.
                #[derive(Deserialize)]
                struct OldEdit {
                    grants: BTreeMap<String, Option<Grant>>,
                    state: State,
                }
                let pending = read_optional(&legacy_journal)?;
                let state = read_optional(&legacy_file)?;
                let cleanup = pending.is_some() || state.is_some();
                let pending = pending
                    .as_deref()
                    .map(serde_json::from_str::<OldEdit>)
                    .transpose()
                    .context("read previous pending state")?;
                let state = match pending.filter(|p| {
                    p.grants
                        .iter()
                        .all(|(alias, target)| grant(doc, alias) == *target)
                }) {
                    Some(p) => p.state,
                    None => state
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .context("read previous device state")?
                        .unwrap_or_default(),
                };
                let tx = self.conn.transaction()?;
                tx.execute(
                    "INSERT INTO local_transport(profile, cleanup_legacy) VALUES (?1, ?2)",
                    params![self.profile, cleanup],
                )?;
                if cleanup {
                    Changes::between(&State::default(), &state).apply(&tx, &self.profile)?;
                }
                tx.commit()?;
                cleanup
            }
        };
        if cleanup {
            // If interrupted here, the committed marker resumes cleanup without importing twice.
            for file in [legacy_journal, legacy_file] {
                match fs::remove_file(&file) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    result => {
                        result.with_context(|| format!("remove migrated {}", file.display()))?
                    }
                }
            }
            sync_directory(path)?;
            self.conn.execute(
                "UPDATE local_transport SET cleanup_legacy=0 WHERE profile=?1",
                [&self.profile],
            )?;
        }
        Ok(())
    }

    pub fn read(&self) -> Result<State> {
        let mut state = State {
            local_address: self.local_address()?,
            ..Default::default()
        };
        let mut peers = self.conn.prepare("SELECT alias, endpoint_id, pairing_id, ticket, bootstrap,
            device_name, platform, capabilities, last_status_change_ms FROM peer_state WHERE profile=?1")?;
        let mut rows = peers.query([&self.profile])?;
        while let Some(r) = rows.next()? {
            let platform: Option<String> = r.get(6)?;
            let capabilities: Option<String> = r.get(7)?;
            state.peers.insert(
                r.get(0)?,
                ObservedPeer {
                    record: Peer {
                        permissions: None,
                        endpoint_id: r.get(1)?,
                        pairing_id: r.get(2)?,
                        ticket: r.get(3)?,
                        device_name: r.get(5)?,
                        platform: platform
                            .map(|p| serde_json::from_value(serde_json::Value::String(p)))
                            .transpose()?,
                        capabilities: capabilities
                            .as_deref()
                            .map(serde_json::from_str)
                            .transpose()?,
                        last_status_change_ms: r.get(8)?,
                    },
                    bootstrap: r.get(4)?,
                },
            );
        }
        let mut notices = self.conn.prepare(
            "SELECT endpoint_id, name, ticket, request_id, pairing_id, expires_at_ms
            FROM pending_unpairs WHERE profile=?1",
        )?;
        let rows = notices.query_map([&self.profile], |r| {
            Ok((
                r.get(0)?,
                PendingUnpair {
                    name: r.get(1)?,
                    ticket: r.get(2)?,
                    request_id: r.get(3)?,
                    pairing_id: r.get(4)?,
                    expires_at_ms: r.get(5)?,
                },
            ))
        })?;
        state.pending_unpairs = rows.collect::<rusqlite::Result<_>>()?;
        Ok(state)
    }

    pub fn ensure_invitations(&self) -> Result<()> {
        // This additive table can coexist with older v1 readers and writers.
        self.conn.execute_batch("CREATE TABLE IF NOT EXISTS pairing_invitations (
            profile BLOB PRIMARY KEY, ticket TEXT NOT NULL, nonce TEXT NOT NULL,
            expires_at_ms INTEGER NOT NULL) WITHOUT ROWID")?;
        Ok(())
    }

    pub fn invitation(&self) -> Result<Option<super::InvitationRecord>> {
        Ok(self.conn.query_row(
            "SELECT ticket, nonce, expires_at_ms FROM pairing_invitations WHERE profile=?1",
            [&self.profile], |r| Ok(super::InvitationRecord {
                ticket: r.get(0)?, nonce: r.get(1)?, expires_at_ms: r.get(2)?,
            }),
        ).optional()?)
    }

    pub fn save_invitation(&self, record: &super::InvitationRecord) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO pairing_invitations
            (profile, ticket, nonce, expires_at_ms) VALUES (?1, ?2, ?3, ?4)",
            params![self.profile, record.ticket, record.nonce, record.expires_at_ms])?;
        Ok(())
    }

    pub fn local_address(&self) -> Result<Option<String>> {
        Ok(self.conn.query_row(
            "SELECT local_address FROM local_transport WHERE profile=?1",
            [&self.profile],
            |r| r.get(0),
        )?)
    }

    pub fn save_address(&self, address: &str) -> Result<()> {
        self.conn.execute("UPDATE local_transport SET local_address=?2 WHERE profile=?1 AND local_address IS NOT ?2",
            params![self.profile, address])?;
        Ok(())
    }

    pub fn stage(&self, targets: &Grants, changes: &Changes) -> Result<()> {
        self.conn.execute(
            "INSERT INTO profile_edits(profile, target_grants, changes) VALUES (?1, ?2, ?3)",
            params![
                self.profile,
                serde_json::to_string(targets)?,
                serde_json::to_string(changes)?
            ],
        )?;
        Ok(())
    }

    pub fn discard(&self) -> Result<()> {
        self.conn.execute(
            "DELETE FROM profile_edits WHERE profile=?1",
            [&self.profile],
        )?;
        Ok(())
    }

    pub fn save(&mut self, changes: &Changes, staged: bool) -> Result<()> {
        let tx = self.conn.transaction()?;
        changes.apply(&tx, &self.profile)?;
        if staged {
            tx.execute(
                "DELETE FROM profile_edits WHERE profile=?1",
                [&self.profile],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn recover(&mut self, path: &Path, doc: &DocumentMut) -> Result<()> {
        let pending: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT target_grants, changes FROM profile_edits WHERE profile=?1",
                [&self.profile],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((grants, changes)) = pending {
            if grants_match(doc, &serde_json::from_str(&grants)?) {
                sync_directory(path)?;
                self.save(&serde_json::from_str(&changes)?, true)?;
            } else {
                self.discard()?;
            }
        }
        Ok(())
    }
}

impl Changes {
    fn apply(&self, conn: &Connection, profile: &[u8]) -> Result<()> {
        if let Some(address) = &self.local_address {
            conn.execute(
                "UPDATE local_transport SET local_address=?2 WHERE profile=?1",
                params![profile, address],
            )?;
        }
        for (alias, observed) in &self.peers {
            if let Some(observed) = observed {
                let p = &observed.record;
                conn.execute("INSERT OR REPLACE INTO peer_state(profile, alias, endpoint_id, pairing_id, ticket,
                    bootstrap, device_name, platform, capabilities, last_status_change_ms)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![profile, alias, p.endpoint_id, p.pairing_id, p.ticket, observed.bootstrap, p.device_name,
                        p.platform.map(|p| p.as_str()), p.capabilities.as_ref().map(serde_json::to_string).transpose()?,
                        p.last_status_change_ms])?;
            } else {
                conn.execute(
                    "DELETE FROM peer_state WHERE profile=?1 AND alias=?2",
                    params![profile, alias],
                )?;
            }
        }
        for (id, notice) in &self.pending_unpairs {
            if let Some(n) = notice {
                conn.execute("INSERT OR REPLACE INTO pending_unpairs(profile, endpoint_id, name, ticket, request_id,
                    pairing_id, expires_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![profile, id, n.name, n.ticket, n.request_id, n.pairing_id, n.expires_at_ms])?;
            } else {
                conn.execute(
                    "DELETE FROM pending_unpairs WHERE profile=?1 AND endpoint_id=?2",
                    params![profile, id],
                )?;
            }
        }
        Ok(())
    }
}
