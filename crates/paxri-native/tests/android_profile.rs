// Exercise Android's profile reader and migration with real native tickets on the host.
#[path = "../../../mobile/android/src/profile.rs"]
mod profile;

use anyhow::Result;
use iroh::{EndpointAddr, SecretKey};
use paxri_config::{PendingUnpair, file};
use paxri_native::EndpointTicket;
use profile::{LegacyPreferences, SavedDevices};
use serde_json::json;
use std::fs;

fn address(seed: u8) -> (String, EndpointTicket) {
    let id = SecretKey::from_bytes(&[seed; 32]).public();
    (id.to_string(), EndpointTicket::new(EndpointAddr::new(id)))
}

#[test]
fn old_install_preserves_pairing_and_retries_only_pending_unpairs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let (id, ticket) = address(3);
    let (other, other_ticket) = address(4);
    let legacy = json!({
        &id: {"ticket": ticket, "name": "工作站", "generation": "first", "platform": "linux",
            "capabilities": {"shell": true}, "last_status_change_ms": 42},
        "pending_unpairs": {&other: {"ticket": other_ticket, "name": "Other", "request_id": "request", "pairing_id": "other"}}
    });
    fs::write(dir.join("peers.json"), legacy.to_string())?;
    fs::write(
        dir.join("gui.toml"),
        "version=1\n[gui]\nappearance='dark' # keep\n",
    )?;
    fs::write(dir.join("terminal-font-size"), "13.5")?;
    fs::write(dir.join("device.key"), b"identity fixture")?;
    let prefs = LegacyPreferences {
        device_name: Some("Phone".into()),
        zoom: Some(1.5),
    };
    let cfg = profile::load(dir, Some(&prefs))?;
    assert_eq!(cfg.device_name.as_deref(), Some("Phone"));
    assert_eq!(cfg.gui.terminal.zoom, Some(1.5));
    assert_eq!(cfg.gui.terminal.font_size, Some(13.5));
    assert!(!cfg.native.upnp);
    assert_eq!(cfg.peers[&id].device_name.as_deref(), Some("工作站"));
    assert_eq!(cfg.peers[&id].pairing_id.as_deref(), Some("first"));
    assert_eq!(cfg.peers[&id].last_status_change_ms, Some(42));
    assert!(cfg.peers[&id].capabilities.unwrap().shell);
    assert_eq!(cfg.peers[&id].ticket, Some(ticket.to_string()));
    assert_eq!(cfg.pending_unpairs[&other].ticket, other_ticket.to_string());
    let deadline = cfg.pending_unpairs[&other].expires_at_ms.unwrap();
    assert!(deadline > paxri_core::connection::unix_time_ms());
    assert_eq!(profile::load(dir, None)?.pending_unpairs[&other].expires_at_ms, Some(deadline));
    assert!(!dir.join("peers.json.migrated").exists());
    assert!(!dir.join("peers.json").exists());
    let path = dir.join("node.toml");
    let expected = SavedDevices::read(&cfg)?;
    let mut revoked = expected.clone();
    revoked.peers.remove(&id);
    revoked.pending_unpairs.remove(&other);
    revoked.pending_unpairs.insert(
        id.clone(),
        PendingUnpair {
            name: "工作站".into(),
            ticket: ticket.to_string(),
            request_id: "revoke".into(),
            pairing_id: Some("first".into()),
            expires_at_ms: Some(123456),
        },
    );
    file::set_device_name(&path, Some("Renamed"))?;
    profile::save(&path, &expected, &revoked)?;
    assert!(profile::save(&path, &expected, &expected).is_err());
    let reopened = profile::load(dir, None)?;
    assert_eq!(reopened.device_name.as_deref(), Some("Renamed"));
    assert_eq!(SavedDevices::read(&reopened)?, revoked);
    assert!(fs::read_to_string(path)?.contains("# keep"));
    assert_eq!(fs::read(dir.join("device.key"))?, b"identity fixture");
    Ok(())
}

#[test]
fn existing_profile_wins_and_aliases_round_trip_through_updates_and_unpair() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let path = dir.join("node.toml");
    let (id, ticket) = address(5);
    fs::write(
        &path,
        format!(
            "version=1\ndevice_name='Current'\n[native]\nupnp=true\n[gui.terminal]\nzoom=1.25\n[peers.lab]\nendpoint_id='{id}' # identity\npairing_id='new'\n[forwards.web]\npeer='lab'\nlisten='127.0.0.1:0'\ntarget='80'\n"
        ),
    )?;
    fs::write(
        dir.join("peers.json"),
        json!({&id: {"ticket": ticket, "generation":"old", "name":"Stale"}}).to_string(),
    )?;
    let cfg = profile::load(
        dir,
        Some(&LegacyPreferences {
            device_name: Some("Old".into()),
            zoom: Some(2.),
        }),
    )?;
    assert!(cfg.native.upnp);
    assert_eq!(cfg.device_name.as_deref(), Some("Current"));
    assert_eq!(cfg.gui.terminal.zoom, Some(1.25));
    let expected = SavedDevices::read(&cfg)?;
    assert_eq!(expected.peers[&id].name, "lab");
    assert_eq!(expected.peers[&id].generation.as_deref(), Some("new"));
    assert_eq!(profile::for_transport(cfg).forwards["web"].peer, id);
    let mut next = expected.clone();
    next.peers.get_mut(&id).unwrap().last_status_change_ms = Some(7);
    let cfg = profile::save(&path, &expected, &next)?;
    assert_eq!(cfg.peers["lab"].last_status_change_ms, Some(7));
    assert_eq!(cfg.peers["lab"].ticket, None);
    assert!(fs::read_to_string(&path)?.contains("# identity"));
    let removed = profile::save(&path, &next, &SavedDevices::default())?;
    assert!(removed.peers.is_empty() && removed.forwards.is_empty());
    Ok(())
}

#[test]
fn corrupt_legacy_data_is_recoverable_without_a_partial_import() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let path = dir.join("node.toml");
    let original = "version=1\n# keep\n";
    fs::write(&path, original)?;
    let (id, _) = address(6);
    let (_, wrong) = address(7);
    for bytes in [
        "{".to_owned(),
        json!({&id: {"ticket": wrong, "name":"Mismatch"}}).to_string(),
    ] {
        fs::write(dir.join("peers.json"), &bytes)?;
        assert!(profile::load(dir, None).is_err());
        assert_eq!(fs::read_to_string(&path)?, original);
        assert_eq!(fs::read_to_string(dir.join("peers.json"))?, bytes);
    }
    Ok(())
}

#[test]
fn failed_node_write_keeps_legacy_peers_for_retry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let (id, ticket) = address(9);
    let legacy = dir.join("peers.json");
    let bytes = json!({&id: {"ticket": ticket, "name": "Desk"}}).to_string();
    fs::write(&legacy, &bytes)?;
    let lock_path = dir.join("node.toml.lock");
    fs::create_dir(&lock_path)?;
    assert!(profile::load(dir, None).is_err());
    assert_eq!(fs::read_to_string(&legacy)?, bytes);
    fs::remove_dir(lock_path)?;
    let config = profile::load(dir, None)?;
    assert_eq!(config.peers[&id].ticket, Some(ticket.to_string()));
    assert!(!legacy.try_exists()?);
    assert!(!dir.join("peers.json.migrated").try_exists()?);
    Ok(())
}

#[test]
fn duplicate_aliases_preserve_legacy_and_conflicting_pairing_generations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("node.toml");
    let (id, _) = address(8);
    let base = format!("version=1\n[peers.a]\nendpoint_id='{id}'\n[peers.b]\nendpoint_id='{id}'\npairing_id='one'\n");
    fs::write(&path, &base)?;
    let cfg = profile::load(dir.path(), None)?;
    let peers = SavedDevices::read(&cfg)?.peers;
    assert_eq!(peers[&id].generation.as_deref(), Some("one"));
    assert!(peers[&id].can_unpair(Some("one"), false));
    assert!(!peers[&id].can_unpair(None, false));
    fs::write(&path, format!("{base}[peers.c]\nendpoint_id='{id}'\npairing_id='two'\n"))?;
    let cfg = profile::load(dir.path(), None)?;
    let devices = SavedDevices::read(&cfg)?;
    let peer = &devices.peers[&id];
    assert!(!peer.can_unpair(Some("one"), false));
    assert!(!peer.can_unpair(Some("two"), false));
    assert!(!peer.can_unpair(Some("stale"), true));
    assert!(peer.can_unpair(Some("one"), true));
    let mut next = devices.clone();
    next.peers.remove(&id);
    profile::save(&path, &devices, &next)?;
    assert!(profile::load(dir.path(), None)?.peers.is_empty());
    Ok(())
}
