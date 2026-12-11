// Exercise Android's profile reader and writer with real native tickets on the host.
#[path = "../../../mobile/android/src/profile.rs"]
mod profile;

use anyhow::Result;
use iroh::{EndpointAddr, SecretKey};
use paxri_config::{PendingUnpair, file, gui::Appearance};
use paxri_native::EndpointTicket;
use profile::SavedDevices;
use std::fs;

fn address(seed: u8) -> (String, EndpointTicket) {
    let id = SecretKey::from_bytes(&[seed; 32]).public();
    (id.to_string(), EndpointTicket::new(EndpointAddr::new(id)))
}

#[test]
fn first_start_uses_node_defaults_even_with_old_android_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let (id, ticket) = address(2);
    let old_peers = serde_json::json!({ &id: {"name": "Desk", "ticket": ticket} }).to_string();
    let existing_files = [
        ("gui.toml", "version=1\n[gui]\nappearance='dark'\n"),
        ("peers.json", old_peers.as_str()),
        ("terminal-font-size", "13.5"),
        ("device.key", "identity fixture"),
    ];
    for (file, contents) in existing_files {
        fs::write(dir.join(file), contents)?;
    }

    // The activity and background service can open the same profile on first launch.
    let start = std::sync::Barrier::new(2);
    let cfg = std::thread::scope(|scope| -> Result<_> {
        let service = scope.spawn(|| {
            start.wait();
            profile::load(dir)
        });
        start.wait();
        let activity = profile::load(dir)?;
        assert_eq!(service.join().unwrap()?.gui, activity.gui);
        Ok(activity)
    })?;
    assert!(cfg.peers.is_empty() && cfg.pending_unpairs.is_empty());
    assert_eq!(cfg.device_name, None);
    assert_eq!(cfg.gui.appearance, Appearance::System);
    assert_eq!(cfg.gui.terminal.font_size, None);
    assert_eq!(cfg.gui.terminal.zoom, None);
    assert!(cfg.gui.keybar.is_some());
    assert!(!cfg.native.upnp);

    let path = dir.join("config.toml");
    let saved = fs::read_to_string(&path)?;
    assert!(saved.contains("[network]"));
    assert_eq!(profile::load(dir)?.gui, cfg.gui);
    assert_eq!(fs::read_to_string(path)?, saved);
    for (file, contents) in existing_files {
        assert_eq!(fs::read_to_string(dir.join(file))?, contents);
    }
    fs::write(dir.join("peers.json"), "{unreadable")?;
    assert!(profile::load(dir)?.peers.is_empty());
    Ok(())
}

#[test]
fn current_profile_preserves_pairings_and_pending_notice_deadlines() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let path = dir.join("config.toml");
    let (id, ticket) = address(3);
    let (other, other_ticket) = address(4);
    fs::write(&path, format!(
        "version = 1 # keep\n\
         [peers.desk]\nendpoint_id='{id}'\nticket='{ticket}'\ndevice_name='工作站'\n\
         pairing_id='first'\nplatform='linux'\ncapabilities.shell=true\nlast_status_change_ms=42\n\
         [pending_unpairs.'{other}']\nticket='{other_ticket}'\nname='Other'\n\
         request_id='request'\npairing_id='other'\nexpires_at_ms=123450\n"
    ))?;
    let cfg = profile::load(dir)?;
    let peer = &cfg.peers["desk"];
    assert_eq!(peer.device_name.as_deref(), Some("工作站"));
    assert_eq!(peer.pairing_id.as_deref(), Some("first"));
    assert_eq!(peer.last_status_change_ms, Some(42));
    assert!(peer.capabilities.unwrap().shell);
    assert_eq!(peer.ticket, Some(ticket.to_string()));
    assert_eq!(cfg.pending_unpairs[&other].ticket, other_ticket.to_string());
    assert_eq!(cfg.pending_unpairs[&other].expires_at_ms, 123450);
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
            expires_at_ms: 123456,
        },
    );
    file::set_device_name(&path, Some("Renamed"))?;
    profile::save(&path, &expected, &revoked)?;
    assert!(profile::save(&path, &expected, &expected).is_err());
    let reopened = profile::load(dir)?;
    assert_eq!(reopened.device_name.as_deref(), Some("Renamed"));
    assert_eq!(SavedDevices::read(&reopened)?, revoked);
    assert!(fs::read_to_string(path)?.contains("# keep"));
    Ok(())
}

#[test]
fn aliases_round_trip_through_updates_and_unpair() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let dir = dir.path();
    let path = dir.join("config.toml");
    let (id, _) = address(5);
    fs::write(
        &path,
        format!(
            "version=1\ndevice_name='Current'\n[native]\nupnp=true\n[gui.terminal]\nzoom=1.25\n[peers.lab]\nendpoint_id='{id}' # identity\npairing_id='new'\n[forwards.web]\npeer='lab'\nlisten='127.0.0.1:0'\ntarget='80'\n"
        ),
    )?;
    let cfg = profile::load(dir)?;
    assert!(cfg.native.upnp);
    assert!(fs::read_to_string(&path)?.contains("[native]"));
    assert_eq!(cfg.device_name.as_deref(), Some("Current"));
    assert_eq!(cfg.gui.terminal.zoom, Some(1.25));
    let expected = SavedDevices::read(&cfg)?;
    assert_eq!(expected.peers[&id].name, "lab");
    assert_eq!(expected.peers[&id].generation.as_deref(), Some("new"));
    assert_eq!(profile::for_transport(cfg).forwards["web"].peer, id);
    let before = (fs::read(&path)?, fs::metadata(&path)?.modified()?);
    let mut next = expected.clone();
    next.peers.get_mut(&id).unwrap().last_status_change_ms = Some(7);
    let cfg = profile::save(&path, &expected, &next)?;
    assert_eq!(cfg.peers["lab"].last_status_change_ms, Some(7));
    assert_eq!(cfg.peers["lab"].ticket, None);
    assert_eq!((fs::read(&path)?, fs::metadata(&path)?.modified()?), before);
    assert_eq!(profile::load(dir)?.peers["lab"].last_status_change_ms, Some(7));
    assert!(fs::read_to_string(&path)?.contains("# identity"));
    let removed = profile::save(&path, &next, &SavedDevices::default())?;
    assert!(removed.peers.is_empty() && removed.forwards.is_empty());
    Ok(())
}

#[test]
fn network_defaults_preserve_saved_turn_settings_under_either_name() -> Result<()> {
    for section in ["network", "native"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(&path, format!("version=1\n[{section}.turn] # transport\nenabled=false\n"))?;
        let cfg = profile::load(dir.path())?;
        assert!(!cfg.native.upnp && !cfg.native.turn.enabled);
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("[network.turn] # transport") && !saved.contains("[native"));
        assert_eq!(profile::load(dir.path())?.native, cfg.native);
        assert_eq!(fs::read_to_string(path)?, saved);
    }
    Ok(())
}

#[test]
fn invalid_current_profile_is_reported_without_writing_defaults() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let original = "version=1\n[pending_unpairs.desk]\nname='Desk'\nticket='addr'\nrequest_id='request'\n";
    fs::write(&path, original)?;
    assert!(profile::load(dir.path()).unwrap_err().to_string().contains("expires_at_ms"));
    assert_eq!(fs::read_to_string(path)?, original);
    Ok(())
}

#[test]
fn duplicate_aliases_preserve_pairing_generation_checks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let (id, _) = address(8);
    let base = format!("version=1\n[peers.a]\nendpoint_id='{id}'\n[peers.b]\nendpoint_id='{id}'\npairing_id='one'\n");
    fs::write(&path, &base)?;
    let cfg = profile::load(dir.path())?;
    let peers = SavedDevices::read(&cfg)?.peers;
    assert_eq!(peers[&id].generation.as_deref(), Some("one"));
    assert!(peers[&id].can_unpair(Some("one"), false));
    assert!(!peers[&id].can_unpair(None, false));
    fs::write(&path, format!("{base}[peers.c]\nendpoint_id='{id}'\npairing_id='two'\n"))?;
    let cfg = profile::load(dir.path())?;
    let devices = SavedDevices::read(&cfg)?;
    let peer = &devices.peers[&id];
    assert!(!peer.can_unpair(Some("one"), false));
    assert!(!peer.can_unpair(Some("two"), false));
    assert!(!peer.can_unpair(Some("stale"), true));
    assert!(peer.can_unpair(Some("one"), true));
    let mut next = devices.clone();
    next.peers.remove(&id);
    profile::save(&path, &devices, &next)?;
    assert!(profile::load(dir.path())?.peers.is_empty());
    Ok(())
}
