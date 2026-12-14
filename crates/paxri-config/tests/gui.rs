use std::{fs, sync::Barrier, thread};

use paxri_config::{
    file::{read_gui, save_gateway, set_gui, set_startup},
    gui::{Appearance, CursorShape, GuiChange, GuiSettings, TabPlacement, TerminalScheme, UpdateChannel},
    parse,
    shortcuts::{ALT, CTRL, SHIFT, Shortcut, TerminalAction, TerminalControls},
    startup::Startup,
};

#[test]
fn terminal_shell_is_a_host_preference_and_survives_appearance_reset() {
    use paxri_config::{file::{read_local, set_gateway}, shell::Shell, startup::GatewayChange};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let initial = "version = 1\n[gateway]\nstartup = 'gui' # keep\n";
    fs::write(&path, initial).unwrap();
    assert_eq!(read_local(&path).unwrap().gateway.shell, Shell::Default);
    let choices = Shell::available();
    assert_eq!(choices.first(), Some(&Shell::Default));
    for shell in choices {
        let saved = set_gateway(&path, GatewayChange::Shell(shell.clone()), false).unwrap();
        assert_eq!(saved.shell, shell);
        set_gui(&path, GuiChange::Reset, false).unwrap();
        assert_eq!(read_local(&path).unwrap().gateway.shell, shell);
    }
    set_gateway(&path, GatewayChange::Shell(Shell::Default), false).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("# keep"));
    assert!(saved.contains("shell = \"default\""));
    let unavailable = if cfg!(windows) { Shell::Sh } else { Shell::Cmd };
    assert!(set_gateway(&path, GatewayChange::Shell(unavailable), false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    assert!(parse(&format!("{initial}shell = 'bash -c anything'\n")).is_err());
}

#[cfg(unix)]
#[test]
fn shell_path_is_checked_without_launching_or_splitting_it() {
    use paxri_config::{file::{read_local, set_gateway}, shell::Shell, startup::GatewayChange};
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let exe = dir.path().join("my $shell");
    let marker = dir.path().join("started");
    fs::write(&path, "version = 1\n[gateway]\nshell = 'default' # keep\n").unwrap();
    fs::write(&exe, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
    let shell = Shell::custom(exe.to_str().unwrap().to_owned()).unwrap();
    let profiles = paxri_config::shell::ShellProfiles::from([("default".into(), exe.display().to_string())]);
    assert_eq!(Shell::resolve("default", &profiles).unwrap(), Shell::Default);
    assert!(Shell::resolve("profile:default", &profiles).is_err());
    let save = |value| set_gateway(&path, GatewayChange::Shell(value), false);
    assert!(save(shell.clone()).is_err());
    assert!(save(Shell::Custom(dir.path().display().to_string())).is_err());
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(Shell::resolve("profile:default", &profiles).unwrap(), shell);
    assert_eq!(Shell::resolve(exe.to_str().unwrap(), &profiles).unwrap(), shell);
    assert!(Shell::resolve(&format!("{} -i", exe.display()), &profiles).is_err());
    save(shell.clone()).unwrap();
    assert!(!marker.exists());
    assert_eq!(read_local(&path).unwrap().gateway.shell, shell);
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("# keep"));
    assert!(save(Shell::Custom(format!("{} -i", exe.display()))).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    fs::remove_file(exe).unwrap();
    assert!(Shell::resolve("profile:default", &profiles).is_err());
    assert_eq!(read_local(&path).unwrap().gateway.shell.program(), None);
    assert!(save(shell).is_err());
    assert!(Shell::custom("relative/sh".into()).is_err());
    assert!(Shell::custom("/bin/sh\n".into()).is_err());
}

#[cfg(unix)]
#[test]
fn named_shell_profiles_track_the_active_path_and_reject_stale_edits() {
    use paxri_config::{
        file::{read_local, set_gateway},
        shell::{Shell, ShellProfile},
        startup::GatewayChange,
    };
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let profile = |name: &str, file: &str| ShellProfile {
        name: name.to_owned(),
        path: dir.path().join(file).display().to_string(),
    };
    let one = profile("Work", "shell one");
    let two = profile("Home", "shell two");
    let renamed = profile("Work 2.0", "shell three");
    for entry in [&one, &two, &renamed] {
        symlink("/bin/sh", &entry.path).unwrap();
    }
    let update = |previous: Option<&ShellProfile>, profile: Option<&ShellProfile>, select| {
        set_gateway(&config, GatewayChange::ShellProfile {
            previous: previous.cloned(), profile: profile.cloned(), select,
        }, true)
    };
    let first = update(None, Some(&one), true).unwrap();
    assert_eq!(first.shell, Shell::Custom(one.path.clone()));
    let both = update(None, Some(&two), false).unwrap();
    assert_eq!(both.shell, first.shell);
    assert_eq!(both.shell_profiles.len(), 2);
    let saved = fs::read_to_string(&config).unwrap().replace(
        &format!("Work = \"{}\"", one.path), &format!("Work = \"{}\" # comment", one.path)
    );
    fs::write(&config, &saved).unwrap();
    assert!(update(None, Some(&one), false).is_err());
    assert!(update(None, Some(&profile("Other", "shell one")), false).is_err());
    assert!(update(Some(&one), Some(&profile("Home", "shell three")), false).is_err());
    assert!(update(Some(&one), Some(&profile("New", "missing")), false).is_err());
    assert_eq!(fs::read_to_string(&config).unwrap(), saved);

    let edited = update(Some(&one), Some(&renamed), false).unwrap();
    assert_eq!(edited.shell, Shell::Custom(renamed.path.clone()));
    assert_eq!(edited.shell_profiles[&renamed.name], renamed.path);
    assert!(!edited.shell_profiles.contains_key("Work"));
    assert!(fs::read_to_string(&config).unwrap().contains("# comment"));
    assert!(update(Some(&one), None, false).is_err());
    set_gui(&config, GuiChange::Reset, false).unwrap();
    assert_eq!(read_local(&config).unwrap().gateway, edited);
    let remaining = update(Some(&two), None, false).unwrap();
    assert_eq!(remaining.shell, edited.shell);
    fs::remove_file(&renamed.path).unwrap();
    let empty = update(Some(&renamed), None, false).unwrap();
    assert_eq!(empty.shell, Shell::Default);
    assert!(empty.shell_profiles.is_empty());
    assert!(!fs::read_to_string(&config).unwrap().contains("shell_profiles"));
}

#[test]
fn reset_app_settings_only_removes_the_gui_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let profile = concat!(
        "version = 1\ndevice_name = 'Desk' # keep this comment\n",
        "[gateway]\nstartup = 'manual'\n[network]\nupnp = false\n",
        "[peers.home]\nendpoint_id = '3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c'\n",
        "[forwards.web]\nlisten = '127.0.0.1:8080'\npeer = 'home'\ntarget = '127.0.0.1:3000'\n",
    );
    fs::write(&path, profile).unwrap();
    for change in [
        GuiChange::Appearance(Appearance::Dark),
        GuiChange::TabPlacement(TabPlacement::Left),
        GuiChange::Zoom(Some(1.5)),
        GuiChange::FontSize(Some(19.)),
        GuiChange::TerminalBell(false),
        GuiChange::Shortcut(TerminalAction::Paste, Some("Ctrl+K".parse().unwrap())),
        GuiChange::Keybar(paxri_config::keybar::KeybarSettings { row_height: 48, ..Default::default() }),
    ] {
        set_gui(&path, change, false).unwrap();
    }
    for _ in 0..2 {
        assert_eq!(set_gui(&path, GuiChange::Reset, false).unwrap(), GuiSettings::default());
        assert_eq!(read_gui(&path).unwrap(), GuiSettings::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), profile);
    }
}

#[test]
fn reset_preserves_unrecognized_settings_and_handles_inline_gui_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let future = "version=1\n[gui]\nappearance = 'dark'\nfuture_setting = 1\n";
    fs::write(&path, future).unwrap();
    assert!(set_gui(&path, GuiChange::Reset, true).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), future);
    fs::write(&path, "version=1\ngui = { appearance = 'dark' }\n[network]\nupnp=false\n").unwrap();
    assert_eq!(set_gui(&path, GuiChange::Reset, true).unwrap(), GuiSettings::default());
    assert_eq!(fs::read_to_string(&path).unwrap(), "version=1\n[network]\nupnp=false\n");
}

#[test]
fn terminal_shortcuts_round_trip_and_conflicting_edits_preserve_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "version = 1\ndevice_name = 'Desk' # keep\n";
    fs::write(&path, original).unwrap();
    let defaults = read_gui(&path).unwrap().controls;
    assert_eq!(defaults, TerminalControls::default());
    assert!(!defaults.x11_forwarding && !defaults.ssh_agent_forwarding);

    let paste = TerminalAction::Paste;
    let change = defaults.rebind(paste, Some(Shortcut::from_keys(CTRL | ALT, "v").unwrap())).unwrap();
    set_gui(&path, GuiChange::Shortcut(paste, change), false).unwrap();
    set_gui(&path, GuiChange::RemoteClipboard(false), false).unwrap();
    set_gui(&path, GuiChange::ClickableLinks(false), false).unwrap();
    set_gui(&path, GuiChange::TerminalBell(false), false).unwrap();
    set_gui(&path, GuiChange::X11Forwarding(true), false).unwrap();
    set_gui(&path, GuiChange::SshAgentForwarding(true), false).unwrap();
    let saved = read_gui(&path).unwrap().controls;
    assert_eq!(saved.resolve(CTRL | ALT, "v"), Some(paste));
    assert_eq!(saved.resolve(CTRL | SHIFT, "v"), None);
    assert!(!saved.remote_clipboard);
    assert!(!saved.clickable_links);
    assert!(!saved.terminal_bell);
    assert!(saved.x11_forwarding && saved.ssh_agent_forwarding);

    let before = fs::read_to_string(&path).unwrap();
    assert!(before.starts_with(original));
    for text in ["Ctrl+=", "Ctrl+Shift++", "a", "Shift+Z", "Ctrl+", "Ctrl+Ctrl+C"] {
        assert!(text.parse().and_then(|chord| saved.rebind(paste, Some(chord))).is_err(), "{text}");
    }
    let conflict = GuiChange::Shortcut(paste, Some("Ctrl++".parse().unwrap()));
    assert!(set_gui(&path, conflict, false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    let off = saved.rebind(paste, Some(Shortcut::disabled())).unwrap();
    let disabled = set_gui(&path, GuiChange::Shortcut(paste, off), false).unwrap().controls;
    assert_eq!(disabled.resolve(CTRL | ALT, "v"), None);
    assert_eq!(disabled.shortcut(paste).to_string(), "Off");
    let reset = disabled.rebind(paste, None).unwrap();
    let restored = set_gui(&path, GuiChange::Shortcut(paste, reset), false).unwrap().controls;
    assert_eq!(restored.shortcut(paste), defaults.shortcut(paste));
    assert!(restored.shortcuts.is_empty());
    assert!(!restored.remote_clipboard);
    set_gui(&path, GuiChange::X11Forwarding(false), false).unwrap();
    let controls = read_gui(&path).unwrap().controls;
    assert!(!controls.x11_forwarding && controls.ssh_agent_forwarding);
}

#[test]
fn retired_copy_switch_is_rejected_without_rewriting_shortcuts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let old = "version=1\n[gui.controls]\ncopy_selection_on_ctrl_c=true\n[gui.controls.shortcuts]\ncopy='Ctrl+K'\n";
    fs::write(&path, old).unwrap();
    assert!(read_gui(&path).unwrap_err().to_string().contains("copy_selection_on_ctrl_c"));
    assert!(set_gui(&path, GuiChange::RemoteClipboard(false), false).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), old);
    fs::write(&path, old.replace("copy_selection_on_ctrl_c=true\n", "")).unwrap();
    assert_eq!(read_gui(&path).unwrap().controls.resolve(CTRL, "k"), Some(TerminalAction::Copy));
}

#[test]
fn editing_one_gui_key_preserves_siblings_comments_and_gateway_data() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let common = "version = 1\ndevice_name = 'Studio' # kept\n";
    fs::write(
        &file,
        format!("{common}\n[gui]\nappearance = 'system' # theme\n"),
    )
    .unwrap();
    let first = set_gui(&file, GuiChange::Appearance(Appearance::Dark), false).unwrap();
    assert_eq!(first.appearance, Appearance::Dark);
    assert_eq!(first.tab_placement, TabPlacement::Top);
    for change in [
        GuiChange::TabPlacement(TabPlacement::Left),
        GuiChange::Scheme(TerminalScheme::Midnight),
        GuiChange::CursorShape(CursorShape::Bar),
        GuiChange::FontFamily("Cascadia Mono".to_owned()),
        GuiChange::FontSize(Some(12.5)),
        GuiChange::Zoom(Some(1.5)),
        GuiChange::LineHeightRatio(Some(1.3)),
        GuiChange::CellWidthRatio(Some(0.55)),
        GuiChange::BlinkCursor(true),
    ] {
        set_gui(&file, change, false).unwrap();
    }
    let text = fs::read_to_string(&file).unwrap();
    assert!(text.starts_with(common) && text.contains("# theme"));
    let gui = parse(&text).unwrap().gui;
    assert_eq!(read_gui(&file).unwrap(), gui);
    assert_eq!(gui.appearance, Appearance::Dark);
    assert_eq!(gui.tab_placement, TabPlacement::Left);
    assert_eq!(gui.terminal.scheme, TerminalScheme::Midnight);
    assert_eq!(gui.terminal.cursor_shape, CursorShape::Bar);
    assert!(gui.terminal.blink_cursor);
    assert_eq!(gui.terminal.font_family, "Cascadia Mono");
    assert_eq!(gui.terminal.font_size, Some(12.5));
    assert_eq!(gui.terminal.zoom, Some(1.5));
    assert_eq!(gui.terminal.line_height_ratio, Some(1.3));
    assert_eq!(gui.terminal.cell_width_ratio, Some(0.55));
    for invalid in [GuiChange::Zoom(Some(0.)), GuiChange::Zoom(Some(f32::NAN)), GuiChange::FontSize(Some(31.)), GuiChange::FontSize(Some(f32::NAN))] {
        assert!(set_gui(&file, invalid, false).is_err());
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
    assert_eq!(set_gui(&file, GuiChange::Zoom(None), false).unwrap().terminal.zoom, None);
    let automatic = set_gui(&file, GuiChange::LineHeightRatio(None), false).unwrap();
    assert!((automatic.terminal.row_height(12.5) - 15.).abs() < 0.001);
    let reset = set_gui(&file, GuiChange::FontSize(None), false).unwrap();
    assert_eq!(reset.terminal.size(), 15.);
    assert_eq!(reset.terminal.width_ratio(), 0.55);
    assert!(!fs::read_to_string(&file).unwrap().contains("letter_spacing"));
    assert!(!fs::read_to_string(&file).unwrap().contains("font_size"));
    assert!(parse(&text.replace("midnight", "typo")).is_err());
    assert!(parse(&text.replace("blink_cursor", "blink_curser")).is_err());
}

#[test]
fn concurrent_gateway_and_desktop_writes_keep_all_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let original = "version=1\n";
    fs::write(&file, original).unwrap();
    let ready = Barrier::new(4);
    thread::scope(|s| {
        for change in [
            GuiChange::BlinkCursor(true),
            GuiChange::Scheme(TerminalScheme::Light),
        ] {
            let (file, ready) = (&file, &ready);
            s.spawn(move || {
                ready.wait();
                set_gui(file, change, false).unwrap();
            });
        }
        s.spawn(|| {
            ready.wait();
            set_startup(&file, Startup::Login).unwrap();
        });
        ready.wait();
        save_gateway(&file, original, format!("{original}device_name='Lab'\n")).unwrap();
    });
    let config = parse(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(config.device_name.as_deref(), Some("Lab"));
    assert_eq!(config.gateway.startup, Startup::Login);
    assert!(config.gui.terminal.blink_cursor);
    assert_eq!(config.gui.terminal.scheme, TerminalScheme::Light);
}

#[test]
fn gateway_merges_local_preferences_but_detects_external_node_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.toml");
    let initial = "# head\nversion = 1";
    fs::write(&file, initial).unwrap();
    set_gui(&file, GuiChange::Scheme(TerminalScheme::Midnight), false).unwrap();
    set_startup(&file, Startup::Temporary).unwrap();
    let merged = save_gateway(&file, initial, format!("{initial}\ndevice_name='Lab'\n")).unwrap();
    let config = parse(&merged).unwrap();
    assert_eq!(config.gui.terminal.scheme, TerminalScheme::Midnight);
    assert_eq!(config.device_name.as_deref(), Some("Lab"));
    assert_eq!(config.gateway.startup, Startup::Temporary);
    let disk_edit = merged.replace("'Lab'", "'Office'");
    fs::write(&file, &disk_edit).unwrap();
    set_gui(&file, GuiChange::BlinkCursor(true), false).unwrap();
    assert!(save_gateway(&file, &merged, merged.replace("'Lab'", "'Studio'")).is_err());
    assert_eq!(
        parse(&fs::read_to_string(file).unwrap())
            .unwrap()
            .device_name
            .as_deref(),
        Some("Office")
    );
}

#[test]
fn fresh_and_partial_nodes_use_defaults_and_offline_edits_target_the_selected_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("profile/config.toml");
    assert_eq!(read_gui(&file).unwrap(), GuiSettings::default());
    assert!(set_gui(&file, GuiChange::BlinkCursor(true), false).is_err());
    let gui = set_gui(&file, GuiChange::CursorShape(CursorShape::Block), true).unwrap();
    assert_eq!(gui.appearance, Appearance::System);
    assert_eq!(gui.terminal.scheme, TerminalScheme::FollowApp);
    assert!(!gui.terminal.blink_cursor);
    assert_eq!(gui.terminal.cursor_shape, CursorShape::Block);
    assert_eq!(read_gui(&file).unwrap(), gui);
}

#[test]
fn terminal_key_rows_keep_order_and_validate_before_saving() {
    use paxri_config::keybar::KeybarSettings;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "version = 1\n[gui]\nappearance = 'dark' # keep\n";
    fs::write(&path, original).unwrap();
    assert!(read_gui(&path).unwrap().keybar.is_none());
    let keys = KeybarSettings {
        row_height: 37,
        haptics: paxri_config::keybar::KeyHaptics::Light,
        rows: vec![vec!["Shift".into(), "F2".into()], vec!["|".into(), "a".into(), "Shift".into()]],
    };
    set_gui(&path, GuiChange::Keybar(keys.clone()), false).unwrap();
    assert_eq!(read_gui(&path).unwrap().keybar.as_deref(), Some(&keys));
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with(original));
    for rows in [vec![vec![]], vec![vec!["not-a-key".into()]]] {
        let invalid = KeybarSettings { rows, ..keys.clone() };
        assert!(set_gui(&path, GuiChange::Keybar(invalid), false).is_err());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);
}

#[test]
fn update_preferences_survive_edits_and_reset_with_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "version=1\n[gui.updates]\nauto_check=true # keep\n").unwrap();
    set_gui(&path, GuiChange::AutoCheck(false), false).unwrap();
    set_gui(&path, GuiChange::UpdateChannel(UpdateChannel::Dev), false).unwrap();
    set_gui(&path, GuiChange::AutoDownload(true), false).unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains("false # keep"));
    let settings = read_gui(&path).unwrap().updates;
    assert!(!settings.auto_check && settings.auto_download);
    assert_eq!(settings.channel, UpdateChannel::Dev);
    assert!(fs::read_to_string(&path).unwrap().contains("channel = \"dev\""));
    let settings = set_gui(&path, GuiChange::Reset, false).unwrap().updates;
    assert!(settings.auto_check && !settings.auto_download);
    assert_eq!(settings.channel, UpdateChannel::Stable);
    fs::write(&path, "version=1\n[gui.updates]\nchannel='unknown'\n").unwrap();
    assert!(read_gui(&path).is_err());
}

#[test]
fn terminal_ratios_survive_resizing_and_reset_independently() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let gui = set_gui(&path, GuiChange::FontSize(Some(20.)), true).unwrap();
    assert_eq!(gui.terminal.height_ratio(), 1.2);
    assert_eq!(gui.terminal.width_ratio(), 0.6);
    set_gui(&path, GuiChange::LineHeightRatio(Some(1.35)), false).unwrap();
    set_gui(&path, GuiChange::CellWidthRatio(Some(0.65)), false).unwrap();
    let saved = set_gui(&path, GuiChange::FontSize(Some(12.5)), false).unwrap();
    assert_eq!(saved, read_gui(&path).unwrap());
    assert_eq!(saved.terminal.height_ratio(), 1.35);
    assert_eq!(saved.terminal.width_ratio(), 0.65);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("line_height_ratio = 1.35"));
    assert!(text.contains("cell_width_ratio = 0.65"));
    for invalid in [
        GuiChange::LineHeightRatio(Some(0.)),
        GuiChange::LineHeightRatio(Some(f32::INFINITY)),
        GuiChange::CellWidthRatio(Some(2.)),
        GuiChange::CellWidthRatio(Some(f32::NAN)),
    ] {
        assert!(set_gui(&path, invalid, false).is_err());
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    let first = set_gui(&path, GuiChange::LineHeightRatio(None), false).unwrap();
    assert_eq!(first.terminal.height_ratio(), 1.2);
    assert_eq!(first.terminal.width_ratio(), 0.65);
    let second = set_gui(&path, GuiChange::CellWidthRatio(None), false).unwrap();
    assert_eq!(second.terminal.width_ratio(), 0.6);
    assert_eq!(second.terminal.size(), 12.5);
}

#[test]
fn retired_pixel_settings_are_ignored_even_after_resizing_or_resetting_ratios() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let old = "version=1\n[gui.terminal]\nfont_size=10.0\nline_height=15 # tall\nletter_spacing=1 # wide\n";
    fs::write(&path, old).unwrap();
    let style = read_gui(&path).unwrap().terminal;
    assert_eq!(style.size(), 10.);
    assert_eq!((style.line_height_ratio, style.cell_width_ratio), (None, None));
    assert_eq!((style.height_ratio(), style.width_ratio()), (1.2, 0.6));
    let resized = set_gui(&path, GuiChange::FontSize(Some(20.)), false).unwrap().terminal;
    assert_eq!((resized.row_height(20.), resized.width_ratio() * 20.), (24., 12.));
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains("_ratio"));
    assert!(text.contains("line_height=15 # tall") && text.contains("letter_spacing=1 # wide"));
    let height = set_gui(&path, GuiChange::LineHeightRatio(Some(1.4)), false).unwrap().terminal;
    assert_eq!((height.height_ratio(), height.width_ratio()), (1.4, 0.6));
    set_gui(&path, GuiChange::CellWidthRatio(Some(0.7)), false).unwrap();
    let width = set_gui(&path, GuiChange::LineHeightRatio(None), false).unwrap().terminal;
    assert_eq!((width.height_ratio(), width.width_ratio()), (1.2, 0.7));
    let reset = set_gui(&path, GuiChange::CellWidthRatio(None), false).unwrap().terminal;
    assert_eq!(reset, resized);
}

#[test]
fn retired_terminal_keys_are_discarded_but_typos_are_rejected() {
    let text = "version=1\n[gui.terminal]\nline_height='unused'\nletter_spacing=999\n";
    let gui = parse(text).unwrap().gui;
    assert_eq!(gui, GuiSettings::default());
    let saved = toml::to_string(&gui).unwrap();
    assert!(!saved.contains("line_height") && !saved.contains("letter_spacing"));
    assert!(parse(&format!("{text}cell_width_rato=0.7\n")).is_err());
    for old in [r#"{"line_height":18}"#, r#"{"letter_spacing":1}"#] {
        assert!(serde_json::from_str::<GuiChange>(old).is_err());
    }
}
