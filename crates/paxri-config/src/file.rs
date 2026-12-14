//! Locked edits to a node profile and its runtime state for desktop and embedded gateways.
mod names;
mod state;
pub use names::{DEFAULT_CONFIG, DEFAULT_LOG, existing_profile, journal_path, prepare_log_names, resolve_owned_profile, resolve_profile, startup_profile_name};
pub use state::{InvitationRecord, local_address_hint, save_invitation, save_local_address_hint, saved_invitation};

use crate::gui::{GuiChange, GuiSettings};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use toml_edit::{DocumentMut, Item, Table, TableLike, ser::ValueSerializer};

#[derive(Default)]
pub struct LocalSettings {
    pub permissions: crate::permissions::Permissions,
    pub device_name: Option<String>,
    pub native: crate::Native,
    pub gateway: crate::startup::GatewaySettings,
    pub gui: GuiSettings,
}

fn read_profile(path: &Path) -> Result<Option<String>> {
    let selected = existing_profile(path)?;
    match read_optional(&selected)? {
        // A concurrent upgrade may have renamed the TOML between lookup and open.
        None if selected.ends_with(names::OLD_CONFIG) => read_optional(&existing_profile(&selected)?),
        text => Ok(text),
    }
}

/// Read and validate a standalone TOML document, including its inline peer definitions.
pub fn read_config(path: &Path) -> Result<crate::Config> {
    let data = read_profile(path)?.ok_or_else(|| std::io::Error::from(ErrorKind::NotFound))
        .with_context(|| format!("read {}", path.display()))?;
    crate::parse(&data)
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("parse {}", path.display()))
}

pub fn read_local(path: &Path) -> Result<LocalSettings> {
    let Some(text) = read_profile(path)? else { return Ok(LocalSettings::default()); };
    let config = state::parse_settings(&text)?;
    Ok(LocalSettings {
        permissions: config.permissions,
        device_name: config.device_name,
        native: config.native,
        gateway: config.gateway,
        gui: config.gui,
    })
}

pub fn read_gui(path: &Path) -> Result<GuiSettings> {
    Ok(read_local(path)?.gui)
}

fn edit(path: &Path, create: bool, update: impl FnOnce(&str) -> Result<String>) -> Result<String> {
    Ok(edit_with(path, create, |current| Ok((update(current)?, ())))?.0)
}

fn edit_with<T>(
    path: &Path,
    create: bool,
    update: impl FnOnce(&str) -> Result<(String, T)>,
) -> Result<(String, T)> {
    with_lock(path, create, |path| {
        let disk = read_optional(path)?;
        ensure!(create || disk.is_some(), "Configuration does not exist: {}", path.display());
        let mut profile = state::Profile::load(path, disk.as_deref().unwrap_or("version = 1\n"))?;
        let (next, result) = update(&profile.text)?;
        let saved = profile.save(path, disk.as_deref(), &next)?;
        Ok((saved, result))
    })
}

/// Create a private directory for a local user profile and its device key.
pub fn prepare_dir(config: &Path) -> Result<()> {
    let dir = config.parent().context("Missing profile directory")?;
    let mut create = fs::DirBuilder::new();
    create.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        create.mode(0o700);
    }
    Ok(create.create(dir)?)
}

/// Serialize a profile edit or a replacement of its associated on-disk state.
pub fn with_lock<T>(path: &Path, create: bool, work: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let selected = resolve_profile(path)?;
    if !selected.ends_with(names::OLD_CONFIG) {
        return lock_path(&selected, create, None, work);
    }
    // A live legacy gateway may exit after resolution. Recheck under its lock so
    // an editor waiting behind migration cannot recreate the retired file or state.
    let mut work = Some(work);
    let result = lock_path(&selected, create, None, |locked| {
        ensure!(existing_profile(&selected)? == selected, "Profile moved during lookup");
        work.take().expect("profile edit runs once")(locked)
    });
    if let Some(work) = work {
        let current = existing_profile(&selected)?;
        if current != selected {
            return lock_path(&current, create, None, work);
        }
    }
    result
}

fn lock_path<T>(path: &Path, create: bool, owner: Option<&fs::Metadata>, work: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
    let path = match path.canonicalize() {
        Ok(path) => path,
        Err(e) if create && e.kind() == ErrorKind::NotFound => std::path::absolute(path)?,
        Err(e) => return Err(e.into()),
    };
    if create {
        fs::create_dir_all(path.parent().context("missing configuration directory")?)?;
    }
    // All profile writers use the same lock, including the Android activity and service.
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true)
        .open(path.with_added_extension("lock"))?;
    if owner.is_some() { inherit_profile_owner(&lock, owner)?; }
    lock.lock()?;
    work(&path)
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path.parent().context("missing profile directory")?)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn inherit_profile_owner(file: &fs::File, owner: Option<&fs::Metadata>) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, fchown};
        if file.metadata()?.uid() == 0
            && let Some(owner) = owner
            && owner.uid() != 0
        {
            fchown(file, Some(owner.uid()), Some(owner.gid()))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (file, owner);
    Ok(())
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().context("missing profile directory")?)?;
    temp.write_all(bytes)?;
    let existing = match fs::metadata(path) {
        Ok(meta) => Some(meta),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    inherit_profile_owner(temp.as_file(), existing.as_ref())?;
    if let Some(meta) = existing {
        temp.as_file().set_permissions(meta.permissions())?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path).with_context(|| format!("save {}", path.display()))?;
    Ok(())
}

pub fn user_config() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = dirs::data_local_dir()?;
    #[cfg(not(windows))]
    let base = dirs::config_dir()?;
    Some(base.join("paxri").join(DEFAULT_CONFIG))
}

// This hint can survive shutdown. Clients verify the live endpoint's configuration
// before using it, including after a crash or a move to another installation.
pub fn gateway_address(config: &Path) -> Option<PathBuf> {
    let bytes = fs::read(config.with_extension("gateway-ipc")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn record_gateway_address(config: &Path, ipc: &Path) -> Result<()> {
    let path = config.with_extension("gateway-ipc");
    let mut temp = NamedTempFile::new_in(path.parent().context("missing profile directory")?)?;
    #[cfg(unix)]
    let ipc = std::path::absolute(ipc)?;
    serde_json::to_writer(temp.as_file_mut(), &ipc)?;
    temp.persist(path)?;
    Ok(())
}

/// Apply a validated edit to the latest revision under the same lock as GUI and gateway writes.
pub fn edit_node(
    path: &Path,
    update: impl FnOnce(&mut DocumentMut, &crate::Config) -> Result<()>,
) -> Result<crate::Config> {
    let (_, config) = edit_with(path, true, |current| {
        let mut config = crate::parse(current).map_err(anyhow::Error::msg)?;
        let mut doc = current.parse()?;
        update(&mut doc, &config)?;
        let text = doc.to_string();
        if text != current {
            config = crate::parse(&text).map_err(anyhow::Error::msg)?;
        }
        Ok((text, config))
    })?;
    Ok(config)
}

pub fn init(path: &Path) -> Result<()> {
    edit_settings(path, true, |_| Ok(()))?;
    Ok(())
}

pub fn read_gateway(path: &Path) -> Result<(String, crate::Config)> {
    edit_with(path, false, |text| {
        let config = crate::parse(text).map_err(anyhow::Error::msg)?;
        Ok((text.to_owned(), config))
    })
}

pub fn remove_peers<'a>(
    doc: &mut DocumentMut,
    aliases: impl IntoIterator<Item = &'a str>,
    forwards: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    for alias in aliases {
        ensure!(subtable(doc.as_table_mut(), "peers")?.remove(alias).is_some(), "Unknown paired device {alias}");
    }
    for name in forwards {
        subtable(doc.as_table_mut(), "forwards")?.remove(name);
    }
    Ok(())
}

pub fn edit_permission(doc: &mut DocumentMut, config: &crate::Config, change: &crate::permissions::Change) -> Result<()> {
    use crate::permissions::Setting;
    fn put(table: &mut dyn TableLike, key: &str, on: bool) {
        let mut value = toml_edit::Value::from(on);
        if let Some(old) = table.get(key).and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        table.insert(key, Item::Value(value));
    }
    let edit = |table: &mut dyn TableLike| match change.setting {
        Setting::AndroidShell(on) => put(table, "android_shell", on),
        Setting::Termux(on) => put(table, "termux", on),
        Setting::Commands(on) => put(table, "commands", on),
        Setting::PortForwarding(on) => put(table, "port_forwarding", on),
        Setting::Inherit(_) => {}
    };
    let Some(id) = &change.device else {
        ensure!(!matches!(change.setting, Setting::Inherit(_)), "Only devices can inherit permissions");
        edit(subtable(doc.as_table_mut(), "permissions")?);
        return Ok(());
    };
    ensure!(config.is_paired(id), "Device is no longer paired");
    let peers = subtable(doc.as_table_mut(), "peers")?;
    for (alias, peer) in &config.peers {
        if !peer.endpoint_id.eq_ignore_ascii_case(id) { continue; }
        let table = subtable(peers, alias)?;
        if matches!(change.setting, Setting::Inherit(true)) {
            table.remove("permissions");
        } else {
            let selected = peer.permissions.unwrap_or_default().resolve(config.permissions);
            let settings = subtable(table, "permissions")?;
            if (cfg!(target_os = "android") || selected.android_shell)
                && !settings.contains_key("android_shell")
            {
                put(settings, "android_shell", selected.android_shell);
            }
            if (cfg!(target_os = "android") || selected.termux || config.permissions.termux)
                && !settings.contains_key("termux")
            {
                put(settings, "termux", selected.termux);
            }
            if !settings.contains_key("commands") { put(settings, "commands", selected.commands); }
            if !settings.contains_key("port_forwarding") { put(settings, "port_forwarding", selected.port_forwarding); }
            edit(settings);
        }
    }
    Ok(())
}

pub fn set_permission(path: &Path, change: &crate::permissions::Change) -> Result<crate::Config> {
    edit_node(path, |doc, config| edit_permission(doc, config, change))
}

pub fn clear_pending(doc: &mut DocumentMut, id: &str) {
    if let Some(table) = doc
        .get_mut("pending_unpairs")
        .and_then(|v| v.as_table_like_mut())
    {
        table.remove(id);
        if table.is_empty() {
            doc.remove("pending_unpairs");
        }
    }
}

pub fn edit_pending(doc: &mut DocumentMut, id: &str, notice: &crate::PendingUnpair) -> Result<()> {
    use toml_edit::value;
    let queue = subtable(doc.as_table_mut(), "pending_unpairs")?;
    let entry = subtable(queue, id)?;
    entry.insert("request_id", value(&notice.request_id));
    entry.insert("ticket", value(&notice.ticket));
    entry.insert("name", value(&notice.name));
    if let Some(generation) = &notice.pairing_id {
        entry.insert("pairing_id", value(generation));
    } else {
        entry.remove("pairing_id");
    }
    entry.insert("expires_at_ms", value(notice.expires_at_ms));
    Ok(())
}

pub fn edit_device_name(doc: &mut DocumentMut, name: Option<&str>) {
    if let Some(name) = name {
        let mut value = toml_edit::Value::from(name);
        if let Some(old) = doc.get("device_name").and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        doc.insert("device_name", Item::Value(value));
    } else {
        doc.remove("device_name");
    }
}

pub fn set_device_name(path: &Path, name: Option<&str>) -> Result<()> {
    edit_settings(path, true, |doc| {
        edit_device_name(doc, name);
        Ok(())
    })?;
    Ok(())
}

pub fn startup(path: &Path) -> Result<crate::startup::Startup> {
    Ok(read_local(path)?.gateway.startup)
}

pub fn set_startup(path: &Path, mode: crate::startup::Startup) -> Result<()> {
    edit_settings(path, true, |doc| {
        subtable(doc.as_table_mut(), "gateway")?.insert("startup", toml_edit::value(mode.as_str()));
        Ok(())
    })?;
    Ok(())
}

fn edit_shell_profile(
    doc: &mut DocumentMut,
    previous: Option<crate::shell::ShellProfile>,
    profile: Option<crate::shell::ShellProfile>,
    select: bool,
) -> Result<()> {
    use crate::shell::Shell;
    let saved = state::parse_settings(&doc.to_string())?.gateway;
    let gateway = subtable(doc.as_table_mut(), "gateway")?;
    let profiles = subtable(gateway, "shell_profiles")?;
    let mut active = false;
    if let Some(old) = &previous {
        ensure!(saved.shell_profiles.get(&old.name) == Some(&old.path),
            "This shell profile changed. Reopen it before editing.");
        active = saved.shell == Shell::Custom(old.path.clone());
    }
    if let Some(new) = profile {
        new.validate(&saved.shell_profiles, previous.as_ref()).map_err(anyhow::Error::msg)?;
        let shell = Shell::Custom(new.path.clone());
        ensure!(shell.is_available(), "{} is unavailable on this device", new.path);
        let value = Some(toml_edit::Value::from(new.path.as_str()));
        if let Some(old) = previous.filter(|old| old.name != new.name) {
            set_renamed_value(profiles, &new.name, &old.name, value);
        } else {
            set_value(profiles, &new.name, value);
        }
        if active || select {
            set_value(gateway, "shell", Some(new.path.into()));
        }
    } else {
        let old = previous.context("Missing shell profile to delete")?;
        profiles.remove(&old.name);
        if profiles.is_empty() {
            gateway.remove("shell_profiles");
        }
        if active {
            set_value(gateway, "shell", Some("default".into()));
        }
    }
    Ok(())
}

pub fn set_gateway(
    path: &Path,
    change: crate::startup::GatewayChange,
    create: bool,
) -> Result<crate::startup::GatewaySettings> {
    let config = edit_settings(path, create, |doc| {
        let gateway = subtable(doc.as_table_mut(), "gateway")?;
        let (key, mut value) = match change {
            crate::startup::GatewayChange::IpcTransport(kind) => ("ipc_transport", toml_edit::Value::from(kind.as_str())),
            crate::startup::GatewayChange::Shell(shell) => {
                ensure!(shell.is_available(), "{} is unavailable on this device", shell.label());
                ("shell", shell.serialize(ValueSerializer::new())?)
            }
            crate::startup::GatewayChange::ShellProfile { previous, profile, select } => {
                return edit_shell_profile(doc, previous, profile, select);
            }
            crate::startup::GatewayChange::SessionKeepAlive(mode) => (
                "session_keep_alive",
                toml_edit::Value::from(mode.as_str()),
            ),
            crate::startup::GatewayChange::BackgroundService(enabled) => {
                ("background_service", toml_edit::Value::from(enabled))
            }
            crate::startup::GatewayChange::ScreenOffKeepAlive(enabled) => {
                ("screen_off_keep_alive", toml_edit::Value::from(enabled))
            }
        };
        if let Some(old) = gateway.get(key).and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        gateway.insert(key, Item::Value(value));
        Ok(())
    })?;
    Ok(config.gateway)
}

pub fn subtable<'a>(table: &'a mut dyn TableLike, key: &str) -> Result<&'a mut dyn TableLike> {
    if !table.contains_key(key) {
        table.insert(key, Item::Table(Table::new()));
    }
    table
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .context("expected a settings table")
}

// TOML floats are f64. Keep the shortest decimal representation of each f32 ratio.
fn ratio_value(ratio: Option<f32>) -> Result<Option<toml_edit::Value>> {
    Ok(ratio.map(|v| v.to_string().parse::<f64>().map(toml_edit::Value::from)).transpose()?)
}

/// Edit GUI keys within a node transaction.
pub fn edit_gui(doc: &mut DocumentMut, change: GuiChange) -> Result<()> {
    let gui = subtable(doc.as_table_mut(), "gui")?;
    let ser = ValueSerializer::new();
    let (table, key, value) = match change {
        GuiChange::Reset => {
            // Don't discard an unrecognized setting from a newer version of the app.
            state::parse_settings(&doc.to_string())?;
            doc.remove("gui");
            return Ok(());
        }
        GuiChange::AutoCheck(v) => (subtable(gui, "updates")?, "auto_check", Some(v.serialize(ser)?)),
        GuiChange::AutoDownload(v) => (subtable(gui, "updates")?, "auto_download", Some(v.serialize(ser)?)),
        GuiChange::UpdateChannel(v) => (subtable(gui, "updates")?, "channel", Some(v.serialize(ser)?)),
        GuiChange::Shortcut(action, shortcut) => (
            subtable(subtable(gui, "controls")?, "shortcuts")?,
            action.key(),
            shortcut.map(|chord| chord.serialize(ser)).transpose()?,
        ),
        GuiChange::RemoteClipboard(enabled) => (
            subtable(gui, "controls")?,
            "remote_clipboard",
            Some(enabled.serialize(ser)?),
        ),
        GuiChange::ClickableLinks(enabled) => (
            subtable(gui, "controls")?,
            "clickable_links",
            Some(enabled.serialize(ser)?),
        ),
        GuiChange::TerminalBell(enabled) => (
            subtable(gui, "controls")?,
            "terminal_bell",
            Some(enabled.serialize(ser)?),
        ),
        GuiChange::X11Forwarding(enabled) => (
            subtable(gui, "controls")?,
            "x11_forwarding",
            Some(enabled.serialize(ser)?),
        ),
        GuiChange::SshAgentForwarding(enabled) => (
            subtable(gui, "controls")?,
            "ssh_agent_forwarding",
            Some(enabled.serialize(ser)?),
        ),
        GuiChange::Keybar(v) => {
            let keys = subtable(gui, "keybar")?;
            for (name, mut value) in [
                ("row_height", v.row_height.serialize(ValueSerializer::new())?),
                ("haptics", v.haptics.serialize(ValueSerializer::new())?),
            ] {
                if let Some(old) = keys.get(name).and_then(Item::as_value) {
                    *value.decor_mut() = old.decor().clone();
                }
                keys.insert(name, Item::Value(value));
            }
            let mut rows = toml_edit::Array::new();
            for row in v.rows {
                let mut value = row.serialize(ValueSerializer::new())?;
                value.decor_mut().set_prefix("\n  ");
                rows.push_formatted(value);
            }
            if !rows.is_empty() {
                rows.set_trailing_comma(true);
                rows.set_trailing("\n");
            }
            (keys, "rows", Some(toml_edit::Value::Array(rows)))
        }
        GuiChange::Appearance(v) => (gui, "appearance", Some(v.serialize(ser)?)),
        GuiChange::TabPlacement(v) => (gui, "tab_placement", Some(v.serialize(ser)?)),
        GuiChange::Scheme(v) => (subtable(gui, "terminal")?, "scheme", Some(v.serialize(ser)?)),
        GuiChange::CursorShape(v) => (
            subtable(gui, "terminal")?,
            "cursor_shape",
            Some(v.serialize(ser)?),
        ),
        GuiChange::FontFamily(v) => (subtable(gui, "terminal")?, "font_family", Some(v.serialize(ser)?)),
        GuiChange::FontSize(v) => (subtable(gui, "terminal")?, "font_size", v.map(|v| v.serialize(ser)).transpose()?),
        GuiChange::Zoom(v) => (subtable(gui, "terminal")?, "zoom", v.map(|v| v.serialize(ser)).transpose()?),
        GuiChange::LineHeightRatio(v) => (subtable(gui, "terminal")?, "line_height_ratio", ratio_value(v)?),
        GuiChange::CellWidthRatio(v) => (subtable(gui, "terminal")?, "cell_width_ratio", ratio_value(v)?),
        GuiChange::BlinkCursor(v) => (
            subtable(gui, "terminal")?,
            "blink_cursor",
            Some(v.serialize(ser)?),
        ),
    };
    if let Some(mut value) = value {
        if let Some(old) = table.get(key).and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        table.insert(key, Item::Value(value));
    } else {
        table.remove(key);
    }
    Ok(())
}

/// Apply a preference edit or reset the GUI table in one locked transaction.
pub fn set_gui(path: &Path, change: GuiChange, create: bool) -> Result<GuiSettings> {
    Ok(edit_settings(path, create, |doc| edit_gui(doc, change))?.gui)
}

fn edit_settings(
    path: &Path,
    create: bool,
    update: impl FnOnce(&mut DocumentMut) -> Result<()>,
) -> Result<crate::Config> {
    // Settings can be edited with the gateway stopped, independently of the state database.
    with_lock(path, create, |path| {
        let disk = read_optional(path)?;
        ensure!(create || disk.is_some(), "Configuration does not exist: {}", path.display());
        let mut doc: DocumentMut = disk.as_deref().unwrap_or("version = 1\n").parse()?;
        let before = doc.to_string();
        update(&mut doc)?;
        let text = doc.to_string();
        let config = state::parse_settings(&text)?;
        if disk.is_none() || text != before {
            replace(path, text.as_bytes())?;
            sync_directory(path)?;
        }
        Ok(config)
    })
}

fn set_value(table: &mut dyn TableLike, key: &str, value: Option<toml_edit::Value>) {
    if let Some(mut value) = value {
        if let Some(old) = table.get_mut(key).and_then(Item::as_value_mut) {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        } else {
            table.insert(key, Item::Value(value));
        }
    } else {
        table.remove(key);
    }
}

fn set_renamed_value(native: &mut dyn TableLike, key: &str, previous: &str, value: Option<toml_edit::Value>) {
    let decor = native.get_key_value(key).or_else(|| native.get_key_value(previous))
        .and_then(|(k, item)| Some((k.leaf_decor().clone(), item.as_value()?.decor().clone())));
    native.remove(previous);
    set_value(native, key, value);
    if let Some((key_decor, value_decor)) = decor
        && let Some((mut k, Item::Value(v))) = native.get_key_value_mut(key)
    {
        *k.leaf_decor_mut() = key_decor;
        *v.decor_mut() = value_decor;
    }
}

fn network_table(doc: &mut DocumentMut) -> Result<&mut dyn TableLike> {
    let root = doc.as_table_mut();
    ensure!(
        !root.contains_key("network") || !root.contains_key("native"),
        "Configuration contains both [network] and [native]"
    );
    if let Some((old_key, settings)) = root.remove_entry("native") {
        let key = toml_edit::Key::new("network")
            .with_leaf_decor(old_key.leaf_decor().clone())
            .with_dotted_decor(old_key.dotted_decor().clone());
        root.insert_formatted(&key, settings);
    }
    subtable(root, "network")
}

/// Apply a platform default only when the profile has no explicit UPnP setting.
pub fn set_default_upnp(doc: &mut DocumentMut, enabled: bool) -> Result<()> {
    let settings = doc.get("network").or_else(|| doc.get("native"));
    if settings.and_then(|table| table.get("upnp")).is_none() {
        network_table(doc)?.insert("upnp", toml_edit::value(enabled));
    }
    Ok(())
}

pub fn set_native(path: &Path, change: crate::NativeChange, create: bool) -> Result<crate::Native> {
    use crate::NativeChange;
    let config = edit_settings(path, create, |doc| {
        use crate::nodes::NodeList;
        let edit = match &change {
            NativeChange::RelayUrls { expected, urls } => Some((NodeList::Relays, expected, urls)),
            NativeChange::NodeUrls { list, expected, urls } => Some((*list, expected, urls)),
            _ => None,
        };
        if let Some((list, expected, urls)) = edit {
            let current = state::parse_settings(&doc.to_string())?.native;
            ensure!(list.configured(&current) == expected.as_deref(),
                "Node selection changed. Reload the saved selection and try again.");
            if let Some(urls) = urls { list.validate(urls).map_err(anyhow::Error::msg)?; }
            let native = network_table(doc)?;
            let (table, key) = match list {
                NodeList::Sources => (native, "directory_urls"),
                NodeList::Relays => (native, "relay_urls"),
                NodeList::Turn => (subtable(native, "turn")?, "urls"),
            };
            let array = urls.as_ref().map(|items| {
                let old = table.get(key).and_then(Item::as_array);
                let mut array = old.cloned().unwrap_or_default();
                array.clear();
                for url in items {
                    let retained = old.and_then(|a| a.iter().find(|v|
                        v.as_str().and_then(|s| s.parse::<crate::Url>().ok()).as_ref() == Some(url)));
                    if let Some(value) = retained { array.push_formatted(value.clone()); }
                    else { array.push(url.as_str()); }
                }
                toml_edit::Value::Array(array)
            });
            if list == NodeList::Relays { set_renamed_value(table, key, "relay_url", array); }
            else { set_value(table, key, array); }
            return Ok(());
        }
        let native = network_table(doc)?;
        let (key, value) = match change {
            NativeChange::Upnp(enabled) => ("upnp", Some(toml_edit::Value::from(enabled))),
            NativeChange::AllowProxyBypass(enabled) => {
                set_renamed_value(native, "allow_proxy_bypass", "lan_port_mapping", Some(enabled.into()));
                return Ok(());
            }
            NativeChange::AllowMultiInterface(enabled) => {
                ("allow_multi_interface", Some(toml_edit::Value::from(enabled)))
            }
            NativeChange::RelayUrl(url) => {
                let validated = url
                    .as_deref()
                    .map(crate::validate_relay_url)
                    .transpose()
                    .map_err(anyhow::Error::msg)?;
                let value = validated.map(|u| toml_edit::Value::from(u.as_str()));
                set_renamed_value(native, "relay_url", "relay_urls", value);
                return Ok(());
            }
            NativeChange::TurnEnabled(enabled) => {
                set_value(subtable(native, "turn")?, "enabled", Some(enabled.into()));
                return Ok(());
            }
            NativeChange::RelayUrls { .. } | NativeChange::NodeUrls { .. } => unreachable!(),
        };
        set_value(native, key, value);
        Ok(())
    })?;
    Ok(config.native)
}

/// Preserve concurrent desktop and startup-policy edits while retaining the gateway's existing
/// conflict check for manually edited peers, rules, comments, and other settings.
pub fn save_gateway(path: &Path, expected: &str, proposed: String) -> Result<String> {
    edit(path, false, |current| {
        if current == expected {
            return Ok(proposed);
        }
        let mut old: DocumentMut = expected.parse()?;
        let mut disk: DocumentMut = current.parse()?;
        let mut next: DocumentMut = proposed.parse()?;
        for key in ["gui", "gateway", "network", "native"] {
            old.remove(key);
            if let Some((key, settings)) = disk.as_table_mut().remove_entry(key) {
                next.as_table_mut().insert_formatted(&key, settings);
            } else {
                next.remove(key);
            }
        }
        ensure!(
            old.to_string() == disk.to_string(),
            "Configuration changed on disk. Restart the gateway before saving."
        );
        let text = next.to_string();
        crate::parse(&text).map_err(anyhow::Error::msg)?;
        Ok(text)
    })
}

#[cfg(test)]
mod network_tests {
    use super::*;
    use crate::NativeChange;

    #[test]
    fn relay_selection_round_trips_and_rejects_stale_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        fs::write(&path, "version = 1\n[native]\n# retain this comment\nrelay_url = 'https://old.example' # home\n")?;
        let old = crate::validate_relay_url("https://old.example").unwrap();
        let new = crate::validate_relay_url("http://localhost:3340").unwrap();
        let both = vec![old.clone(), new.clone()];
        let edit = |expected, urls| set_native(&path, NativeChange::RelayUrls { expected, urls }, false);
        let saved = edit(Some(vec![old.clone()]), Some(both.clone()))?;
        assert_eq!(saved.configured_relays(), Some(both.as_slice()));
        let disk = fs::read_to_string(&path)?;
        assert!(disk.contains("# retain this comment") && disk.contains("# home") && !disk.contains("relay_url ="));
        assert_eq!(read_local(&path)?.native, saved);
        assert!(edit(Some(vec![old.clone()]), None).is_err());
        let duplicate = crate::validate_relay_url("https://old.example.").unwrap();
        assert!(edit(Some(both.clone()), Some(vec![old, duplicate])).is_err());
        assert!(edit(Some(both.clone()), Some(vec!["ftp://relay.invalid".parse()?])).is_err());
        assert_eq!(fs::read_to_string(&path)?, disk);
        assert_eq!(edit(Some(both), Some(vec![]))?.configured_relays(), Some([].as_slice()));
        assert_eq!(edit(Some(vec![]), None)?.configured_relays(), None);
        assert!(crate::parse("version=1\n[network]\nrelay_url='https://a.test'\nrelay_urls=[]").is_err());
        Ok(())
    }

    #[test]
    fn legacy_network_tables_keep_their_values_and_comments_on_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        for settings in [
            "[native] # router\nupnp=true\n[native.turn] # transport\n# keep\nenabled = false # flag\n",
            "[native.turn] # transport\n# keep\nenabled=false\n",
            "# keep\nnative  = { turn = { enabled = false } } # transport\n",
            "# keep\nnative . turn . enabled = false # transport\n",
        ] {
            let original = format!("version=1\n{settings}");
            fs::write(&path, &original)?;
            assert!(!read_local(&path)?.native.turn.enabled);
            assert_eq!(fs::read_to_string(&path)?, original);
            assert!(set_native(&path, NativeChange::TurnEnabled(true), false)?.turn.enabled);
            let expected = original.replace("native", "network").replace("false", "true");
            assert_eq!(fs::read_to_string(&path)?, expected);
        }
        Ok(())
    }

    #[test]
    fn conflicting_network_table_names_leave_the_profile_untouched() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        for tables in ["[native]\n[network.turn]\n", "[network]\n[native.turn]\n"] {
            let original = format!("version=1\n{tables}");
            fs::write(&path, &original)?;
            assert!(read_local(&path).is_err());
            assert!(set_native(&path, NativeChange::Upnp(false), false).is_err());
            assert_eq!(fs::read_to_string(&path)?, original);
        }
        Ok(())
    }

    #[test]
    fn unpair_notices_require_a_deadline_and_reading_never_extends_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        let notice = "version = 1 # keep\n[pending_unpairs.desk]\nname='Desk'\nticket='addr'\nrequest_id='one'\n";
        fs::write(&path, notice)?;
        assert!(read_gateway(&path).unwrap_err().to_string().contains("expires_at_ms"));
        assert!(read_local(&path).is_err());
        assert_eq!(fs::read_to_string(&path)?, notice);

        let valid = format!("{notice}expires_at_ms=90 # saved before shutdown\n");
        fs::write(&path, &valid)?;
        let (text, config) = read_gateway(&path)?;
        assert_eq!(config.pending_unpairs["desk"].expires_at_ms, 90);
        assert_eq!(read_gateway(&path)?.0, text);
        assert_eq!(fs::read_to_string(&path)?, "version = 1 # keep\n");
        let db = rusqlite::Connection::open(dir.path().join("state.db"))?;
        let deadline: i64 = db.query_row("SELECT expires_at_ms FROM pending_unpairs WHERE endpoint_id='desk'", [], |row| row.get(0))?;
        assert_eq!(deadline, 90);
        Ok(())
    }

    #[test]
    fn offline_device_name_round_trips_without_rewriting_other_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        assert_eq!(read_local(&path)?.device_name, None);
        set_device_name(&path, Some("First name"))?;
        assert_eq!(read_local(&path)?.device_name.as_deref(), Some("First name"));

        let other_settings = "version = 1\n[gateway]\nstartup = 'manual' # keep this\n";
        fs::write(&path, format!("device_name = 'Old' # display name\n{other_settings}"))?;
        set_device_name(&path, Some("工作站"))?;
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("# display name"));
        assert_eq!(crate::parse(&saved).unwrap().device_name.as_deref(), Some("工作站"));
        assert!(set_device_name(&path, Some("two\nlines")).is_err());
        assert_eq!(fs::read_to_string(&path)?, saved);
        set_device_name(&path, None)?;
        assert_eq!(fs::read_to_string(&path)?, other_settings);
        Ok(())
    }

    #[test]
    fn renamed_network_settings_survive_stale_gateway_writes_and_invalid_relay_input() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        let initial = "version = 1\n[native]\nlan_port_mapping = true # keep this\n[native.turn]\nurls=[]\n";
        fs::write(&path, initial)?;
        assert!(read_local(&path)?.native.upnp);
        set_native(&path, NativeChange::Upnp(false), false)?;
        let url = "https://relay.example.org/";
        set_native(&path, NativeChange::RelayUrl(Some(url.into())), false)?;
        save_gateway(&path, initial, format!("device_name = 'test'\n{initial}"))?;
        let before = fs::read_to_string(&path)?;
        assert!(before.contains("# keep this"));
        assert!(before.contains("[network]") && before.contains("[network.turn]"));
        assert!(!before.contains("[native"));
        assert!(
            set_native(
                &path,
                NativeChange::RelayUrl(Some("ftp://invalid".into())),
                false
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&path)?, before);
        let native = crate::parse(&before).unwrap().native;
        assert!(!native.upnp && native.allow_proxy_bypass);
        assert_eq!(native.relay_url.unwrap().as_str(), url);
        assert_eq!(native.turn.urls, Some(vec![]));
        assert!(
            set_native(&path, NativeChange::RelayUrl(None), false)?
                .relay_url
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn bypass_preserves_legacy_profiles_comments_and_status_wire_format() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        fs::write(&path, "version=1\n[native]\nlan_port_mapping = true # routing\n")?;
        let previous = read_local(&path)?.native;
        assert!(previous.allow_proxy_bypass);
        let updated = set_native(&path, NativeChange::AllowProxyBypass(false), false)?;
        assert!(!updated.allow_proxy_bypass && previous.transport_changed(&updated));
        let multi = set_native(&path, NativeChange::AllowMultiInterface(true), false)?;
        assert!(multi.allow_multi_interface && updated.transport_changed(&multi));
        assert!(read_local(&path)?.native.allow_multi_interface);
        let multi_off = set_native(&path, NativeChange::AllowMultiInterface(false), false)?;
        assert!(!multi_off.allow_multi_interface);
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("allow_proxy_bypass = false # routing") && !saved.contains("lan_port_mapping"));
        assert!(!read_local(&path)?.native.allow_proxy_bypass);
        let wire = serde_json::to_value(&previous)?;
        assert_eq!(wire["lan_port_mapping"], true);
        assert!(wire.get("allow_proxy_bypass").is_none());
        assert!(serde_json::from_value::<crate::Native>(wire)?.allow_proxy_bypass);
        Ok(())
    }

    #[test]
    fn gateway_session_keep_alive_round_trips_and_survives_gateway_saves() -> Result<()> {
        use crate::startup::{GatewayChange, SessionKeepAlive};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        let initial = "version = 1\n[gateway]\nstartup = 'gui' # keep\n";
        fs::write(&path, initial)?;
        assert_eq!(
            read_local(&path)?.gateway.session_keep_alive,
            SessionKeepAlive::Minutes5
        );
        use crate::startup::IpcTransport;
        assert_eq!(read_local(&path)?.gateway.ipc_transport, IpcTransport::Socket);
        for kind in IpcTransport::ALL {
            let saved = set_gateway(&path, GatewayChange::IpcTransport(kind), false)?;
            assert_eq!(saved.ipc_transport, kind);
            assert_eq!(read_local(&path)?.gateway.ipc_transport, kind);
        }
        for mode in SessionKeepAlive::ALL {
            let updated = set_gateway(&path, GatewayChange::SessionKeepAlive(mode), false)?;
            assert_eq!(updated.session_keep_alive, mode);
            assert_eq!(read_local(&path)?.gateway.session_keep_alive, mode);
        }
        save_gateway(&path, initial, format!("device_name = 'host'\n{initial}"))?;
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("# keep"));
        assert_eq!(
            crate::parse(&saved).unwrap().gateway.session_keep_alive,
            SessionKeepAlive::Forever
        );
        assert!(crate::parse(&saved.replace("forever", "invalid")).is_err());
        assert_eq!(crate::parse(&saved).unwrap().gateway.ipc_transport, IpcTransport::Fifo);
        assert!(crate::parse(&saved.replace("fifo", "invalid")).is_err());

        assert!(read_local(&path)?.gateway.background_service);
        assert!(read_local(&path)?.gateway.screen_off_keep_alive);
        let updated = set_gateway(&path, GatewayChange::BackgroundService(false), false)?;
        assert!(!updated.background_service);
        assert!(updated.screen_off_keep_alive);
        let updated = set_gateway(&path, GatewayChange::ScreenOffKeepAlive(false), false)?;
        assert!(!updated.background_service);
        assert!(!updated.screen_off_keep_alive);
        let reloaded = read_local(&path)?.gateway;
        assert!(!reloaded.background_service);
        assert!(!reloaded.screen_off_keep_alive);
        assert!(fs::read_to_string(&path)?.contains("# keep"));
        Ok(())
    }

    #[test]
    fn gateway_limits_load_validate_and_survive_gateway_saves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        let initial = "\
version = 1
[gateway]
startup = 'manual'
[gateway.limits]
max_peers = 12 # custom cap
max_terminal_sessions = 24
max_forwards = 20
max_forwards_per_peer = 5
max_reverse_listeners = 10
max_concurrent_streams = 128
";
        fs::write(&path, initial)?;
        let local = read_local(&path)?;
        assert_eq!(local.gateway.limits.max_peers, 12);
        assert_eq!(local.gateway.limits.max_terminal_sessions, 24);
        assert_eq!(local.gateway.limits.max_forwards, 20);
        assert_eq!(local.gateway.limits.effective_max_forwards_per_peer(), 5);
        assert_eq!(local.gateway.limits.max_reverse_listeners, 10);
        assert_eq!(local.gateway.limits.max_concurrent_streams, 128);

        save_gateway(&path, initial, format!("device_name = 'srv'\n{initial}"))?;
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("# custom cap"));
        let parsed = crate::parse(&saved).unwrap();
        assert_eq!(parsed.gateway.limits, local.gateway.limits);
        assert!(crate::parse(&saved.replace("max_peers = 12", "max_peers = 0")).is_err());
        assert!(crate::parse(&saved.replace("max_forwards = 20", "max_forwards = 999")).is_err());
        Ok(())
    }

    #[test]
    fn relay_url_validation_normalizes_and_shares_node_toml_with_gui() -> Result<()> {
        assert_eq!(
            crate::validate_relay_url("https://relay.example.org")
                .unwrap()
                .as_str(),
            "https://relay.example.org/"
        );
        assert_eq!(
            crate::validate_relay_url("http://127.0.0.1:3340")
                .unwrap()
                .as_str(),
            "http://127.0.0.1:3340/"
        );
        let bad_url = crate::validate_relay_url("not a url").unwrap_err();
        assert_eq!(bad_url, "Relay URL \"not a url\" is not a valid URL");
        let bad_scheme = crate::validate_relay_url("ftp://relay.example.org").unwrap_err();
        assert_eq!(bad_scheme, "Relay URL requires an HTTP(S) URL with a host");
        assert!(crate::validate_relay_url("mailto:user@example.org").is_err());

        let dir = tempfile::tempdir()?;
        let path = dir.path().join(DEFAULT_CONFIG);
        set_gui(&path, GuiChange::Appearance(crate::gui::Appearance::Dark), true)?;
        let native = set_native(
            &path,
            NativeChange::RelayUrl(Some("https://relay.example.org".into())),
            true,
        )?;
        assert_eq!(
            native.relay_url.as_ref().map(url::Url::as_str),
            Some("https://relay.example.org/")
        );

        let local = read_local(&path)?;
        assert_eq!(local.gui.appearance, crate::gui::Appearance::Dark);
        assert_eq!(
            local.native.relay_url.as_ref().map(url::Url::as_str),
            Some("https://relay.example.org/")
        );

        let before = fs::read_to_string(&path)?;
        let err = set_native(&path, NativeChange::RelayUrl(Some("not a url".into())), true)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Relay URL \"not a url\" is not a valid URL");
        assert_eq!(fs::read_to_string(&path)?, before);

        let cleared = set_native(&path, NativeChange::RelayUrl(None), true)?;
        assert!(cleared.relay_url.is_none());
        let local = read_local(&path)?;
        assert_eq!(local.gui.appearance, crate::gui::Appearance::Dark);
        assert!(local.native.relay_url.is_none());

        fs::write(&path, "version = 1\n[network]\nrelay_url = 'ftp://invalid'\n")?;
        assert!(read_local(&path).is_err());
        Ok(())
    }
}
