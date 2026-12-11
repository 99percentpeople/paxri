use super::*;
use crate::file::{edit_node, read_gateway};

#[test]
fn upgrading_keeps_grants_and_history_and_discards_the_invitation_token() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("work.toml");
    let id = "ab".repeat(32);
    let token = "c2".repeat(16);
    let config = format!(
        "# user profile\nversion=1\n[peers.lab]\nendpoint_id='{id}' # grant\npairing_id='generation'\n"
    );
    fs::write(
        &file,
        format!(
            "pairing_code='paxri1.address.{token}'\npairing_code_expires_at_ms=5\n{config}ticket='peer-address'\ndevice_name='Office'\nplatform='linux'\nlast_status_change_ms=9\n"
        ),
    )?;
    let (_, loaded) = read_gateway(&file)?;
    assert_eq!(fs::read_to_string(&file)?, config);
    let state = dir.path().join("state.db");
    let bytes = fs::read(&state)?;
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    assert!(
        !bytes
            .windows(token.len())
            .any(|part| part == token.as_bytes())
    );
    assert_eq!(loaded.peers["lab"].ticket.as_deref(), Some("peer-address"));
    assert_eq!(loaded.peers["lab"].last_status_change_ms, Some(9));
    assert_eq!(local_address_hint(&file)?.as_deref(), Some("address"));
    let modified = (
        fs::metadata(&file)?.modified()?,
        fs::metadata(&state)?.modified()?,
    );
    assert_eq!(
        read_gateway(&file)?.1.peers["lab"].device_name.as_deref(),
        Some("Office")
    );
    assert_eq!(
        modified,
        (
            fs::metadata(&file)?.modified()?,
            fs::metadata(&state)?.modified()?
        )
    );
    assert!(!file.with_added_extension("state.pending").exists());
    Ok(())
}

#[test]
fn observed_addresses_follow_the_grant_and_preserve_explicit_bootstrap_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.toml");
    let initial = format!(
        "version=1\n[peers.lab]\n\"ticket\"='seed' # manual\nendpoint_id='{}'\n",
        "ad".repeat(32)
    );
    fs::write(&file, &initial)?;
    edit_node(&file, |doc, _| {
        doc["peers"]["lab"]
            .as_table_like_mut()
            .unwrap()
            .insert("ticket", toml_edit::value("learned"));
        doc["peers"]["lab"]["last_status_change_ms"] = toml_edit::value(42);
        Ok(())
    })?;
    assert_eq!(fs::read_to_string(&file)?, initial);
    assert_eq!(
        read_gateway(&file)?.1.peers["lab"].ticket.as_deref(),
        Some("learned")
    );
    let renamed = initial.replace("[peers.lab]", "[peers.office]");
    fs::write(&file, &renamed)?;
    assert_eq!(
        read_gateway(&file)?.1.peers["office"].ticket.as_deref(),
        Some("learned")
    );
    fs::write(&file, renamed.replace("'seed'", "'new-seed'"))?;
    let (_, config) = read_gateway(&file)?;
    assert_eq!(config.peers["office"].ticket.as_deref(), Some("new-seed"));
    assert_eq!(config.peers["office"].last_status_change_ms, Some(42));
    fs::write(&file, renamed.replace(&"ad".repeat(32), &"ef".repeat(32)))?;
    assert_eq!(
        read_gateway(&file)?.1.peers["office"].last_status_change_ms,
        None
    );
    fs::write(&file, "version=1\n")?;
    assert!(read_gateway(&file)?.1.peers.is_empty());
    Ok(())
}

#[test]
fn learning_an_address_preserves_inline_format_and_windows_line_endings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.toml");
    let original = format!(
        "# manual\r\nversion=1\r\npeers = {{ lab = {{ endpoint_id = '{}', 'ticket' = 'seed' }} }}",
        "ad".repeat(32)
    );
    fs::write(&file, &original)?;
    let modified = fs::metadata(&file)?.modified()?;
    edit_node(&file, |doc, _| {
        doc["peers"]["lab"]["ticket"] = toml_edit::value("learned");
        Ok(())
    })?;
    assert_eq!(
        read_gateway(&file)?.1.peers["lab"].ticket.as_deref(),
        Some("learned")
    );
    assert_eq!(fs::read_to_string(&file)?, original);
    assert_eq!(fs::metadata(&file)?.modified()?, modified);
    Ok(())
}

#[test]
fn interrupted_unpair_recovers_only_if_the_grant_was_revoked() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.toml");
    let id = "ab".repeat(32);
    let before = format!("version=1\n[peers.lab]\nendpoint_id='{id}'\npairing_id='one'\n");
    let after = "version=1\n";
    let mut state = State::default();
    state.pending_unpairs.insert(
        id.clone(),
        PendingUnpair {
            name: "lab".into(),
            ticket: "addr".into(),
            request_id: "withdraw".into(),
            pairing_id: Some("one".into()),
            expires_at_ms: 12345,
        },
    );
    let targets = changed_grants(&before.parse()?, &after.parse()?);
    let delta = Changes::between(&State::default(), &state);
    let restored = before
        .replace("[peers.lab]", "[peers.office]")
        .replace("'one'", "'two'");
    for (config, committed) in [(before.as_str(), false), (&restored, false), (after, true)] {
        fs::write(&file, &before)?;
        Database::open(&file, &before.parse()?)?.stage(&targets, &delta)?;
        fs::write(&file, format!("# concurrent UI edit\n{config}"))?;
        for _ in 0..2 {
            let loaded = read_gateway(&file)?.1;
            assert_eq!(loaded.pending_unpairs.contains_key(&id), committed);
            assert_eq!(loaded.is_paired(&id), !committed);
        }
        let db = rusqlite::Connection::open(dir.path().join("state.db"))?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM profile_edits", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
    }
    Ok(())
}
#[test]
fn committed_unpair_survives_a_failed_database_publication() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let id = "ab".repeat(32);
    fs::write(
        &path,
        format!("version=1\n[peers.lab]\nendpoint_id='{id}'\npairing_id='one'\n"),
    )?;
    read_gateway(&path)?;
    let db = rusqlite::Connection::open(dir.path().join("state.db"))?;
    db.execute_batch(
        "CREATE TRIGGER fail_publish BEFORE INSERT ON pending_unpairs
        BEGIN SELECT RAISE(ABORT, 'simulated publication failure'); END",
    )?;
    let notice = PendingUnpair {
        name: "lab".into(),
        ticket: "addr".into(),
        request_id: "withdraw".into(),
        pairing_id: Some("one".into()),
        expires_at_ms: 12345,
    };
    let current = edit_node(&path, |doc, _| {
        crate::file::remove_peers(doc, ["lab"], [])?;
        crate::file::edit_pending(doc, &id, &notice)
    })?;
    assert!(!current.is_paired(&id));
    assert!(
        !crate::parse(&fs::read_to_string(&path)?)
            .unwrap()
            .is_paired(&id)
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM profile_edits", [], |r| r
            .get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM pending_unpairs", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    db.execute_batch("DROP TRIGGER fail_publish")?;
    let reopened = read_gateway(&path)?.1;
    assert!(!reopened.is_paired(&id));
    assert_eq!(reopened.pending_unpairs[&id], notice);
    assert_eq!(
        db.query_row("SELECT count(*) FROM profile_edits", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn profiles_in_one_directory_keep_independent_rows_and_udp_hints() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let id = "ab".repeat(32);
    let initial = format!("version=1\n[peers.lab]\nendpoint_id='{id}'\npairing_id='same'\n");
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<()> {
        let mut threads = Vec::new();
        for name in ["home", "work"] {
            let path = dir.path().join(format!("{name}.toml"));
            fs::write(&path, &initial)?;
            let (id, start) = (&id, &start);
            threads.push(scope.spawn(move || -> Result<()> {
                start.wait();
                edit_node(&path, |doc, _| {
                    doc["peers"]["lab"]["device_name"] = toml_edit::value(name);
                    crate::file::edit_pending(
                        doc,
                        id,
                        &PendingUnpair {
                            name: name.into(),
                            ticket: "address".into(),
                            request_id: name.into(),
                            pairing_id: Some("previous".into()),
                            expires_at_ms: 1000,
                        },
                    )
                })?;
                save_local_address_hint(&path, name.to_owned())?;
                Ok(())
            }));
        }
        for thread in threads {
            thread.join().unwrap()?;
        }
        Ok(())
    })?;
    for name in ["home", "work"] {
        let path = dir.path().join(format!("{name}.toml"));
        let (_, config) = read_gateway(&path)?;
        assert_eq!(config.peers["lab"].device_name.as_deref(), Some(name));
        assert_eq!(config.pending_unpairs[&id].request_id, name);
        assert_eq!(local_address_hint(&path)?.as_deref(), Some(name));
        assert_eq!(fs::read_to_string(&path)?, initial);
    }
    let work = dir.path().join("work.toml");
    let path = dir.path().join("state.db");
    let timestamp = fs::metadata(&path)?.modified()?;
    save_local_address_hint(&work, "work".into())?;
    assert_eq!(fs::metadata(path)?.modified()?, timestamp);
    Ok(())
}

#[test]
fn observing_a_peer_preserves_concurrently_edited_inline_preferences() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    fs::write(
        &path,
        format!(
            "'gui' = {{ appearance='system' }} # local\nversion=1\n[peers.lab]\nendpoint_id='{}'\n",
            "ad".repeat(32)
        ),
    )?;
    let (expected, _) = read_gateway(&path)?;
    crate::file::set_gui(
        &path,
        crate::gui::GuiChange::Appearance(crate::gui::Appearance::Dark),
        false,
    )?;
    let before = (fs::read(&path)?, fs::metadata(&path)?.modified()?);
    let mut update: DocumentMut = expected.parse()?;
    update["peers"]["lab"]["last_status_change_ms"] = toml_edit::value(12);
    crate::file::save_gateway(&path, &expected, update.to_string())?;
    assert_eq!(
        read_gateway(&path)?.1.peers["lab"].last_status_change_ms,
        Some(12)
    );
    assert_eq!((fs::read(&path)?, fs::metadata(&path)?.modified()?), before);
    Ok(())
}

#[test]
fn a_state_change_only_writes_the_affected_rows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let initial = format!(
        "version=1\n[peers.a]\nendpoint_id='{}'\n[peers.b]\nendpoint_id='{}'\n",
        "ab".repeat(32),
        "cd".repeat(32)
    );
    fs::write(&path, &initial)?;
    edit_node(&path, |doc, _| {
        for alias in ["a", "b"] {
            doc["peers"][alias]["device_name"] = toml_edit::value(alias);
        }
        Ok(())
    })?;
    let db = rusqlite::Connection::open(dir.path().join("state.db"))?;
    for event in ["INSERT", "UPDATE", "DELETE"] {
        let record = if event == "DELETE" { "OLD" } else { "NEW" };
        db.execute_batch(&format!(
            "CREATE TRIGGER protect_{event} BEFORE {event} ON peer_state
            WHEN {record}.alias='b' BEGIN SELECT RAISE(ABORT, 'unexpected write to b'); END"
        ))?;
    }
    edit_node(&path, |doc, _| {
        doc["peers"]["a"]["last_status_change_ms"] = toml_edit::value(7);
        Ok(())
    })?;
    assert_eq!(
        read_gateway(&path)?.1.peers["a"].last_status_change_ms,
        Some(7)
    );
    assert_eq!(fs::read_to_string(&path)?, initial);
    Ok(())
}

#[test]
fn json_import_resolves_interrupted_edits_before_removing_old_files() -> Result<()> {
    let id = "da".repeat(32);
    let grant = format!("[peers.lab]\nendpoint_id='{id}'\npairing_id='first'\n");
    for committed in [false, true] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let text = if committed {
            "version=1\n".into()
        } else {
            format!("version=1\n{grant}")
        };
        fs::write(&path, &text)?;
        let old = serde_json::json!({"local_address": "original"});
        let pending = serde_json::json!({
            "grants": {"lab": null},
            "state": {"local_address": "new", "pending_unpairs": {
                &id: {"name": "lab", "ticket": "address", "request_id": "request",
                      "pairing_id": "first", "expires_at_ms": 987654321}
            }}
        });
        fs::write(
            path.with_added_extension("state.json"),
            serde_json::to_vec(&old)?,
        )?;
        fs::write(
            path.with_added_extension("state.pending"),
            serde_json::to_vec(&pending)?,
        )?;
        for _ in 0..2 {
            let cfg = read_gateway(&path)?.1;
            assert_eq!(
                cfg.pending_unpairs.get(&id).map(|n| n.expires_at_ms),
                committed.then_some(987654321)
            );
            assert_eq!(cfg.is_paired(&id), !committed);
            assert_eq!(
                local_address_hint(&path)?.as_deref(),
                Some(if committed { "new" } else { "original" })
            );
        }
        assert_eq!(fs::read_to_string(&path)?, text);
        assert!(!path.with_added_extension("state.json").exists());
        assert!(!path.with_added_extension("state.pending").exists());
    }
    Ok(())
}

#[test]
fn unrelated_database_is_preserved_and_offline_settings_still_work() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let database = dir.path().join("state.db");
    let db = rusqlite::Connection::open(&database)?;
    db.execute_batch("CREATE TABLE other(data TEXT); INSERT INTO other VALUES ('keep')")?;
    crate::file::set_device_name(&path, Some("Desk"))?;
    assert_eq!(
        crate::file::read_local(&path)?.device_name.as_deref(),
        Some("Desk")
    );
    assert!(read_gateway(&path).is_err());
    let count: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(count, 1);
    assert_eq!(
        db.query_row("SELECT data FROM other", [], |r| r.get::<_, String>(0))?,
        "keep"
    );
    Ok(())
}
