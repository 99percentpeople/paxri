//! Profile filenames, including recovery of an interrupted default-profile rename.
use super::{inherit_profile_owner, lock_path, state::db, sync_directory};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub const DEFAULT_CONFIG: &str = "config.toml";
pub const DEFAULT_LOG: &str = "log.jsonl";
pub(super) const OLD_CONFIG: &str = "node.toml";
const RENAMED: &str = "node.toml -> config.toml";
const LOG_NAMES: &str = "log.jsonl reserved for default profile";

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn marked(conn: &Connection, name: &str) -> Result<bool> {
    let table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='storage_migrations')",
        [], |row| row.get(0),
    )?;
    Ok(table
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM storage_migrations WHERE name=?)",
            [name],
            |row| row.get(0),
        )?)
}

fn mark(conn: &Connection, name: &str) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS storage_migrations (name TEXT PRIMARY KEY) WITHOUT ROWID",
    )?;
    conn.execute("INSERT INTO storage_migrations VALUES (?)", [name])?;
    Ok(())
}

fn was_renamed(path: &Path) -> Result<bool> {
    let db = path.with_file_name("state.db");
    if !db.try_exists()? {
        return Ok(false);
    }
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    marked(&conn, RENAMED)
}

/// Installed login and boot tasks retain their identifier across the filename change.
/// Their historical command-line argument is resolved by the same migration marker.
pub fn startup_profile_name(path: &Path) -> Result<PathBuf> {
    if (path.ends_with(DEFAULT_CONFIG) || path.ends_with(OLD_CONFIG)) && was_renamed(path)? {
        // If someone later creates a separate node.toml, keep both task IDs distinct.
        let name = if path.ends_with(OLD_CONFIG) && exists(path)? {
            DEFAULT_CONFIG
        } else {
            OLD_CONFIG
        };
        Ok(path.with_file_name(name))
    } else {
        Ok(path.to_owned())
    }
}

fn check_move(from: &Path, to: &Path) -> Result<bool> {
    if !exists(from)? {
        return Ok(false);
    }
    ensure!(
        fs::metadata(from)?.is_file(),
        "Cannot migrate {}: expected a file",
        from.display()
    );
    ensure!(
        !exists(to)?,
        "Cannot migrate {}: {} already exists",
        from.display(),
        to.display()
    );
    Ok(true)
}

fn move_if_present(from: &Path, to: &Path) -> Result<()> {
    if check_move(from, to)? {
        fs::rename(from, to)
            .with_context(|| format!("move {} to {}", from.display(), to.display()))?;
    }
    Ok(())
}

fn reserved_log_profile(profile: &Path) -> bool {
    profile
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("toml"))
        && profile.file_stem().is_some_and(|s| {
            s == "log" || (cfg!(any(windows, target_os = "macos")) && s.eq_ignore_ascii_case("log"))
        })
}

pub fn journal_path(profile: &Path) -> PathBuf {
    if profile.ends_with(DEFAULT_CONFIG) {
        profile.with_file_name(DEFAULT_LOG)
    } else if reserved_log_profile(profile) {
        profile
            .with_file_name("logs")
            .join(profile.file_name().unwrap())
            .with_added_extension("jsonl")
    } else if profile
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
    {
        profile.with_extension("jsonl")
    } else {
        profile.with_added_extension("jsonl")
    }
}

/// Prepare the journal under the profile lock. The SQLite write lock also
/// serializes reservation of the shared historical name across profiles.
pub fn prepare_log_names(profile: &Path) -> Result<()> {
    if profile.ends_with(DEFAULT_CONFIG) || reserved_log_profile(profile) {
        reserve_log_name(profile)?;
    }
    let path = journal_path(profile);
    if path.parent() != profile.parent() {
        fs::create_dir_all(path.parent().context("missing log directory")?)?;
    }
    if !exists(&path)? {
        // A pre-existing custom config.toml used config.jsonl.
        let previous = profile.with_extension("jsonl");
        if profile.ends_with(DEFAULT_CONFIG) && exists(&previous)? {
            move_if_present(&previous, &path)?;
        } else {
            let legacy = profile.with_extension("network.jsonl");
            if !exists(&legacy.with_extension("toml"))? {
                move_if_present(&legacy, &path)?;
            }
        }
    }
    Ok(())
}

fn reserve_log_name(profile: &Path) -> Result<()> {
    let mut conn = db::connect(profile)?;
    if marked(&conn, LOG_NAMES)? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !marked(&tx, LOG_NAMES)? {
        let dir = profile.parent().context("missing profile directory")?;
        // Case-sensitive volumes can hold separate log.jsonl and LOG.jsonl.
        // Profiles differing only in their TOML extension can instead share one
        // historical filename. Check the full move set before changing any files.
        let mut sources = std::collections::BTreeMap::new();
        for entry in fs::read_dir(dir)? {
            let custom = entry?.path();
            if !reserved_log_profile(&custom) || !custom.is_file() {
                continue;
            }
            let source = custom.with_extension("jsonl");
            let target = journal_path(&custom);
            if check_move(&source, &target)? {
                ensure!(
                    sources.insert(source.clone(), target).is_none(),
                    "Ambiguous legacy log {}",
                    source.display()
                );
            }
        }
        for (source, target) in sources {
            fs::create_dir_all(target.parent().unwrap())?;
            move_if_present(&source, &target)?;
            sync_directory(&target)?;
        }
        sync_directory(profile)?;
        mark(&tx, LOG_NAMES)?;
    }
    tx.commit()?;
    Ok(())
}

fn move_state(old: &Path) -> Result<()> {
    let mut conn = db::connect(old)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !marked(&tx, RENAMED)? {
        for table in [
            "local_transport",
            "peer_state",
            "pending_unpairs",
            "profile_edits",
            "pairing_invitations",
        ] {
            if table == "pairing_invitations"
                && !tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='pairing_invitations')",
                    [],
                    |r| r.get::<_, bool>(0),
                )?
            {
                continue;
            }
            let conflict: bool = tx.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE profile=?)"),
                [DEFAULT_CONFIG.as_bytes()],
                |r| r.get(0),
            )?;
            ensure!(
                !conflict,
                "state.db already contains a separate {DEFAULT_CONFIG} profile"
            );
            tx.execute(
                &format!("UPDATE {table} SET profile=?1 WHERE profile=?2"),
                [DEFAULT_CONFIG.as_bytes(), OLD_CONFIG.as_bytes()],
            )?;
        }
        mark(&tx, RENAMED)?;
    }
    tx.commit()?;
    Ok(())
}

/// Locate an existing profile for inspection or IPC discovery without moving its files.
pub fn existing_profile(path: &Path) -> Result<PathBuf> {
    if !(path.ends_with(DEFAULT_CONFIG) || path.ends_with(OLD_CONFIG)) || exists(path)? {
        return Ok(path.to_owned());
    }
    if path.ends_with(DEFAULT_CONFIG) {
        let old = path.with_file_name(OLD_CONFIG);
        if exists(&old)? {
            return Ok(old);
        }
    } else {
        let new = path.with_file_name(DEFAULT_CONFIG);
        if exists(&new)? && was_renamed(&new)? {
            return Ok(new);
        }
    }
    Ok(path.to_owned())
}

/// Resolve old launch arguments and migrate the previous default only when the
/// destination TOML is absent. Two existing TOMLs always denote separate profiles.
pub fn resolve_profile(path: &Path) -> Result<PathBuf> {
    resolve(path, false)
}

/// Called by the gateway after taking its actual device key lock, including
/// when an external launcher supplies a key outside the profile directory.
pub fn resolve_owned_profile(path: &Path) -> Result<PathBuf> {
    resolve(path, true)
}

fn resolve(path: &Path, owns_key: bool) -> Result<PathBuf> {
    let selected = existing_profile(path)?;
    if !selected.ends_with(OLD_CONFIG) {
        return Ok(selected);
    }
    let old = selected;
    let current = old.with_file_name(DEFAULT_CONFIG);
    if !exists(&old)? || exists(&current)? {
        // A concurrent migration may have published the new name during lookup.
        return existing_profile(path);
    }

    let current = std::path::absolute(&current)?;
    let old = current.with_file_name(OLD_CONFIG);
    let owner = match fs::metadata(&old) {
        Ok(owner) => Some(owner),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    lock_path(&current, true, owner.as_ref(), |_| {
        lock_path(&old, true, owner.as_ref(), |_| {
            if exists(&current)? {
                return Ok(if exists(&old)? {
                    path.to_owned()
                } else {
                    current.clone()
                });
            }
            check_move(&old, &current)?;
            // An old running gateway keeps writing its startup path. Defer until it exits.
            let _key_lock = if owns_key {
                None
            } else {
                let lock = fs::File::options()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(old.with_file_name("device.key.gateway.lock"))?;
                inherit_profile_owner(&lock, owner.as_ref())?;
                match lock.try_lock() {
                    Err(std::fs::TryLockError::WouldBlock) => return Ok(old.clone()),
                    Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
                    Ok(()) => Some(lock),
                }
            };
            let mut files = vec![
                (
                    old.with_added_extension("state.json"),
                    current.with_added_extension("state.json"),
                ),
                (
                    old.with_added_extension("state.pending"),
                    current.with_added_extension("state.pending"),
                ),
                (
                    old.with_extension("gateway-ipc"),
                    current.with_extension("gateway-ipc"),
                ),
                (
                    old.with_extension("nodes-cache.json"),
                    current.with_extension("nodes-cache.json"),
                ),
            ];
            reserve_log_name(&old)?;
            let old_log = old.with_extension("jsonl");
            let network_log = old.with_extension("network.jsonl");
            let log = old.with_file_name(DEFAULT_LOG);
            if exists(&old_log)? {
                files.push((old_log, log));
            } else if exists(&network_log)?
                && !exists(&old.with_extension("network.toml"))?
                && (!exists(&log)? || !was_renamed(&old)?)
            {
                files.push((network_log, log));
            }
            for (from, to) in &files {
                check_move(from, to)?;
            }
            move_state(&old)?;
            for (from, to) in files {
                move_if_present(&from, &to)?;
            }
            // The TOML is the completion point. An interruption before it re-enters
            // this block and resumes the remaining moves using the committed marker.
            sync_directory(&old)?;
            move_if_present(&old, &current)?;
            sync_directory(&current)?;
            Ok(current.clone())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumes_rekeyed_state_and_keeps_old_launch_arguments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join(OLD_CONFIG);
        let new = dir.path().join(DEFAULT_CONFIG);
        let original = "# device\nversion=1\ndevice_name='Desk'\n";
        fs::write(&old, original)?;
        fs::write(old.with_extension("jsonl"), "{\"kind\":\"custom\"}\n")?;
        fs::write(old.with_extension("gateway-ipc"), "fixture endpoint")?;
        fs::write(old.with_extension("nodes-cache.json"), "fixture cache")?;
        let conn = db::connect(&old)?;
        let profile = OLD_CONFIG.as_bytes();
        conn.execute(
            "INSERT INTO local_transport VALUES (?1,'port hint',0)",
            [profile],
        )?;
        conn.execute(
            "INSERT INTO local_transport VALUES (?1,'other hint',0)",
            [b"work.toml".as_slice()],
        )?;
        conn.execute("INSERT INTO peer_state(profile,alias,endpoint_id,last_status_change_ms) VALUES (?1,'desk','endpoint',42)", [profile])?;
        conn.execute("INSERT INTO pending_unpairs VALUES (?1,'endpoint','Desk','ticket','request','pair',700)", [profile])?;
        conn.execute("INSERT INTO profile_edits VALUES (?1,'{}','{}')", [profile])?;
        conn.execute_batch("CREATE TABLE pairing_invitations(profile BLOB PRIMARY KEY, ticket TEXT, nonce TEXT, expires_at_ms INTEGER)")?;
        conn.execute(
            "INSERT INTO pairing_invitations VALUES (?1,'ticket','fixture',123)",
            [profile],
        )?;

        // Simulate loss of power after the database commit and one sidecar move.
        move_state(&old)?;
        fs::rename(
            old.with_extension("nodes-cache.json"),
            new.with_extension("nodes-cache.json"),
        )?;
        std::thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(|| resolve_profile(&old));
            assert_eq!(resolve_profile(&new)?, new);
            assert_eq!(other.join().unwrap()?, new);
            Ok(())
        })?;
        assert_eq!(startup_profile_name(&new)?, old);
        assert_eq!(fs::read_to_string(&new)?, original);
        assert!(!old.exists());
        assert_eq!(
            fs::read_to_string(new.with_extension("nodes-cache.json"))?,
            "fixture cache"
        );
        assert_eq!(
            fs::read_to_string(new.with_extension("gateway-ipc"))?,
            "fixture endpoint"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(DEFAULT_LOG))?,
            "{\"kind\":\"custom\"}\n"
        );
        for table in [
            "local_transport",
            "peer_state",
            "pending_unpairs",
            "profile_edits",
            "pairing_invitations",
        ] {
            let count = |name: &str| {
                conn.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE profile=?"),
                    [name.as_bytes()],
                    |r| r.get::<_, i64>(0),
                )
            };
            assert_eq!(
                (count(OLD_CONFIG)?, count(DEFAULT_CONFIG)?),
                (0, 1),
                "{table}"
            );
        }
        assert_eq!(
            conn.query_row("SELECT expires_at_ms FROM pairing_invitations", [], |r| r
                .get::<_, i64>(
                0
            ))?,
            123
        );
        assert_eq!(
            conn.query_row(
                "SELECT local_address FROM local_transport WHERE profile=?",
                [b"work.toml".as_slice()],
                |r| r.get::<_, String>(0)
            )?,
            "other hint"
        );
        Ok(())
    }

    #[test]
    fn defers_live_gateway_and_keeps_independent_profiles_separate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join(OLD_CONFIG);
        let new = dir.path().join(DEFAULT_CONFIG);
        fs::write(&old, "version=1\n")?;
        let live = fs::File::create(dir.path().join("device.key.gateway.lock"))?;
        live.lock()?;
        assert_eq!(resolve_profile(&new)?, old);
        assert!(!new.exists());
        drop(live);
        fs::write(&new, "version=1\ndevice_name='other'\n")?;
        assert_eq!(resolve_profile(&old)?, old);
        assert_eq!(resolve_profile(&new)?, new);
        assert_eq!(startup_profile_name(&new)?, new);
        Ok(())
    }

    #[test]
    fn inspection_preserves_legacy_files_and_migration_rejects_a_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join(OLD_CONFIG);
        let new = dir.path().join(DEFAULT_CONFIG);
        fs::write(&old, "version=1\ndevice_name='Desk'\n")?;
        assert_eq!(
            super::super::read_local(&new)?.device_name.as_deref(),
            Some("Desk")
        );
        assert!(old.exists() && !new.exists() && !dir.path().join("state.db").exists());
        resolve_profile(&new)?;
        assert_eq!(
            super::super::read_config(&old)?.device_name.as_deref(),
            Some("Desk")
        );
        fs::write(&old, "version=1\n")?;
        assert_ne!(startup_profile_name(&old)?, startup_profile_name(&new)?);

        let invalid = tempfile::tempdir()?;
        let old = invalid.path().join(OLD_CONFIG);
        let new = invalid.path().join(DEFAULT_CONFIG);
        fs::create_dir(&old)?;
        assert!(resolve_profile(&new).is_err());
        assert!(old.is_dir() && !new.exists() && !invalid.path().join("state.db").exists());
        Ok(())
    }

    #[test]
    fn rejects_unrelated_destination_state_and_preserves_both_journals() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let old = dir.path().join(OLD_CONFIG);
        let new = dir.path().join(DEFAULT_CONFIG);
        fs::write(&old, "version=1\n")?;
        let conn = db::connect(&old)?;
        conn.execute(
            "INSERT INTO local_transport(profile) VALUES (?)",
            [DEFAULT_CONFIG.as_bytes()],
        )?;
        assert!(resolve_profile(&new).is_err());
        assert!(old.exists() && !new.exists());
        conn.execute("DELETE FROM local_transport", [])?;
        let own = old.with_extension("jsonl");
        let target = dir.path().join(DEFAULT_LOG);
        fs::write(&own, "old")?;
        fs::write(&target, "other")?;
        assert!(resolve_profile(&new).is_err());
        assert_eq!(
            (fs::read_to_string(own)?, fs::read_to_string(target)?),
            ("old".into(), "other".into())
        );
        Ok(())
    }

    #[test]
    fn distinguishes_separate_logs_and_refuses_shared_legacy_names() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let lower = root.join("log.toml");
        let upper = root.join("LOG.toml");
        fs::write(&lower, "version=1\n")?;
        // Case-insensitive volumes cannot hold both fixtures.
        if upper.exists() {
            return Ok(());
        }
        fs::write(&upper, "version=1\n")?;
        fs::write(lower.with_extension("jsonl"), "lower")?;
        fs::write(upper.with_extension("jsonl"), "upper")?;
        let duplicate = root.join("log.TOML");
        fs::write(&duplicate, "version=1\n")?;
        assert!(prepare_log_names(&lower).is_err());
        assert_eq!(fs::read_to_string(lower.with_extension("jsonl"))?, "lower");
        assert_eq!(fs::read_to_string(upper.with_extension("jsonl"))?, "upper");
        fs::remove_file(duplicate)?;
        prepare_log_names(&lower)?;
        assert_eq!(fs::read_to_string(journal_path(&lower))?, "lower");
        assert_eq!(fs::read_to_string(journal_path(&upper))?, "upper");
        Ok(())
    }

    #[test]
    fn ignores_profile_directories_and_leaves_invalid_legacy_logs_in_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let default = dir.path().join(DEFAULT_CONFIG);
        fs::create_dir(dir.path().join("log.toml"))?;
        let log = journal_path(&default);
        fs::write(&log, "default history")?;
        prepare_log_names(&default)?;
        assert_eq!(fs::read_to_string(&log)?, "default history");
        fs::remove_file(&log)?;
        for (profile, old) in [
            (&default, "config.jsonl"),
            (&dir.path().join("work.toml"), "work.network.jsonl"),
        ] {
            let old = dir.path().join(old);
            fs::create_dir(&old)?;
            assert!(prepare_log_names(profile).is_err());
            assert!(old.is_dir() && !journal_path(profile).exists());
        }
        Ok(())
    }

    #[test]
    fn preserves_existing_custom_log_toml_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let custom = dir.path().join("log.toml");
        let new = dir.path().join(DEFAULT_CONFIG);
        let old = dir.path().join(OLD_CONFIG);
        fs::write(&old, "version=1\n")?;
        fs::write(&custom, "version=1\n")?;
        fs::write(old.with_extension("network.jsonl"), "default history")?;
        fs::write(custom.with_extension("jsonl"), "custom history")?;
        resolve_profile(&new)?;
        assert_eq!(fs::read_to_string(journal_path(&new))?, "default history");
        assert_eq!(fs::read_to_string(journal_path(&custom))?, "custom history");
        prepare_log_names(&custom)?;
        assert_eq!(fs::read_to_string(journal_path(&new))?, "default history");
        Ok(())
    }
}
