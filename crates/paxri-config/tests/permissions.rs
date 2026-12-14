use anyhow::Result;
use paxri_config::{
    file, parse,
    permissions::{Change, Setting},
};
use std::fs;

#[test]
fn device_settings_survive_reloads_follow_identity_and_reset_as_a_group() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let id = "ab".repeat(32);
    let other = "cd".repeat(32);
    fs::write(
        &path,
        format!(
            "version=1\n[permissions]\ncommands=true # retain\n[peers.lab]\nendpoint_id='{id}'\n[peers.alias]\nendpoint_id='{}'\n[peers.other]\nendpoint_id='{other}'\n",
            id.to_ascii_uppercase()
        ),
    )?;
    let set = |device: Option<&str>, setting| {
        file::set_permission(
            &path,
            &Change {
                device: device.map(str::to_owned),
                setting,
            },
        )
    };
    let initial = file::read_config(&path)?;
    assert!(initial.allows_commands(&id) && initial.allows_forwarding(&id));
    assert!(!initial.allows_commands(&"ef".repeat(32)) && !initial.allows_forwarding("lab"));
    set(None, Setting::Commands(false))?;
    set(Some(&id), Setting::Inherit(false))?;
    set(Some(&id), Setting::Commands(true))?;
    set(None, Setting::PortForwarding(false))?;
    let (_, cfg) = file::read_gateway(&path)?;
    assert!(cfg.allows_commands(&id.to_ascii_uppercase()) && cfg.allows_forwarding(&id));
    assert!(!cfg.allows_commands(&other) && !cfg.allows_forwarding(&other));
    assert_eq!(cfg.policy().devices.len(), 1);
    let text = fs::read_to_string(&path)?;
    assert!(text.contains("[peers.lab.permissions]") && text.contains("[peers.alias.permissions]"));
    assert!(text.contains("false # retain"));
    assert!(set(Some("lab"), Setting::Commands(true)).is_err());
    assert!(set(None, Setting::Inherit(true)).is_err());
    assert_eq!(text, fs::read_to_string(&path)?);
    let cfg = set(Some(&id), Setting::Inherit(true))?;
    assert!(!cfg.allows_commands(&id) && !cfg.allows_forwarding(&id));
    assert!(!fs::read_to_string(&path)?.contains(".permissions]"));
    set(None, Setting::Commands(true))?;
    let cfg = set(Some(&id), Setting::Commands(false))?;
    assert!(cfg.allows_commands(&other) && !cfg.allows_commands(&id));
    file::edit_node(&path, |doc, _| {
        file::remove_peers(doc, ["lab", "alias"], [])
    })?;
    assert!(file::read_config(&path)?.policy().devices.is_empty());
    Ok(())
}

#[test]
fn partial_device_tables_inherit_missing_fields_and_conflicts_fail_closed() {
    let id = "ab".repeat(32);
    let config = format!(
        "version=1\n[permissions]\nport_forwarding=false\n[peers.lab]\nendpoint_id='{id}'\n[peers.lab.permissions]\ncommands=false\n"
    );
    let cfg = parse(&config).unwrap();
    assert!(!cfg.allows_commands(&id) && !cfg.allows_forwarding(&id));
    assert!(parse(&format!("{config}command=true")).is_err());
    assert!(
        parse(&format!(
            "{config}[peers.second]\nendpoint_id='{id}'\n[peers.second.permissions]\ncommands=true"
        ))
        .is_err()
    );
}

#[test]
fn android_shell_requires_a_separate_grant_even_with_legacy_custom_permissions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.toml");
    let id = "ab".repeat(32);
    let other = "cd".repeat(32);
    fs::write(&file, format!(
        "version=1\n[peers.phone]\nendpoint_id='{id}'\n[peers.phone.permissions]\ncommands=true # legacy\nport_forwarding=false\n[peers.other]\nendpoint_id='{other}'\n"
    ))?;
    let set = |device: Option<&str>, setting| {
        file::set_permission(&file, &Change { device: device.map(str::to_owned), setting })
    };
    let initial = file::read_config(&file)?;
    assert!(initial.allows_commands(&id));
    assert!(!initial.allows_android_shell(&id) && !initial.allows_android_shell(&other));
    let cfg = set(Some(&id), Setting::AndroidShell(true))?;
    assert!(cfg.allows_android_shell(&id) && !cfg.allows_android_shell(&other));
    assert!(!cfg.allows_forwarding(&id));
    set(Some(&id), Setting::AndroidShell(false))?;
    let cfg = set(None, Setting::AndroidShell(true))?;
    assert!(!cfg.allows_android_shell(&id) && cfg.allows_android_shell(&other));
    assert!(!cfg.allows_android_shell("unknown"));
    assert!(fs::read_to_string(&file)?.contains("commands=true # legacy"));
    let cfg = set(Some(&id), Setting::Inherit(true))?;
    assert!(cfg.allows_android_shell(&id));
    Ok(())
}

#[test]
fn retired_termux_grants_cannot_override_remote_terminal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.toml");
    let id = "ab".repeat(32);
    let other = "cd".repeat(32);
    for allowed in [false, true] {
        let opposite = !allowed;
        let text = format!(
            "version=1\n[permissions]\nandroid_shell={allowed}\ntermux={opposite}\n\
             [peers.lab]\nendpoint_id='{id}'\n[peers.lab.permissions]\n\
             android_shell={opposite} # keep\ntermux={allowed}\n[peers.other]\nendpoint_id='{other}'\n"
        );
        fs::write(&path, &text)?;
        let cfg = file::read_config(&path)?;
        assert_eq!(cfg.allows_android_shell(&other), allowed);
        assert_eq!(cfg.allows_android_shell(&id), opposite);
        assert!(!serde_json::to_string(&cfg.policy())?.contains("termux"));
        assert!(parse(&text.replace("termux=", "termux_typo=")).is_err());
        assert!(parse(&text.replace("termux=", "termux='invalid' #")).is_err());

        for device in [None, Some(id.clone())] {
            file::set_permission(&path, &Change { device, setting: Setting::AndroidShell(allowed) })?;
        }
        let updated = fs::read_to_string(&path)?;
        assert!(updated.contains("# keep") && !updated.contains("termux"));
        let cfg = file::read_config(&path)?;
        assert_eq!(cfg.allows_android_shell(&id), allowed);
        assert_eq!(cfg.allows_android_shell(&other), allowed);
    }
    Ok(())
}
