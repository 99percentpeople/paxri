//! English display names for the tables and keys presented by the settings editor.
use super::{Icon, SettingSpec, SettingsSection, SettingsTable};

pub const DEVICE: SettingsSection =
    SettingsSection::new(SettingsTable::Root, "This device", Icon::Monitor);
pub const GATEWAY: SettingsSection =
    SettingsSection::new(SettingsTable::Named("gateway"), "Gateway", Icon::Server);
pub const PERMISSIONS: SettingsSection =
    SettingsSection::new(SettingsTable::Named("permissions"), "Permissions", Icon::ShieldCheck);
pub const COMMANDS: SettingSpec = SettingSpec::new(
    "commands", "Command execution",
    "Allow paired devices to open shells, run commands and transfer files on this device.",
    "permissions allow deny terminal exec file copy",
);
pub const ANDROID_SHELL: SettingSpec = SettingSpec::new(
    "android_shell", "Remote terminal",
    "Allow a shell with access to private files, device keys and other paired devices through the Paxri CLI.",
    "permissions remote terminal shell android",
);
pub const TERMUX: SettingSpec = SettingSpec::new(
    "termux", "Remote Termux sessions",
    "Allow requests to open Termux on this phone. Requires Remote terminal. Only allow devices you trust with your Termux files.",
    "permissions remote terminal shell termux android",
);
pub const PORT_FORWARDING: SettingSpec = SettingSpec::new(
    "port_forwarding", "Port forwarding",
    "Allow paired devices to access TCP and UDP ports, open listeners and manage forwarding rules.",
    "permissions allow deny proxy reverse forwarding",
);
pub const NETWORK: SettingsSection =
    SettingsSection::new(SettingsTable::Named("network"), "Network", Icon::Globe);
pub const APPEARANCE: SettingsSection =
    SettingsSection::new(SettingsTable::Named("gui"), "Appearance", Icon::Sun);
pub const TERMINAL_APPEARANCE: SettingsSection = SettingsSection::new(
    SettingsTable::Named("gui.terminal"),
    "Terminal appearance",
    Icon::Terminal,
);
pub const INTERFACE: SettingsSection =
    SettingsSection::new(SettingsTable::Named("gui"), "Interface", Icon::Settings);
pub const TERMINAL: SettingsSection =
    SettingsSection::new(SettingsTable::Terminal, "Terminal", Icon::Terminal);
pub const SESSIONS: SettingsSection =
    SettingsSection::new(GATEWAY.table, "Sessions", Icon::Terminal);
pub const SHELL_PROFILES: SettingsSection =
    SettingsSection::new(SettingsTable::Named("gateway.shell_profiles"), "Shell profiles", Icon::Terminal);
pub const SHELL_EDITOR: SettingsSection =
    SettingsSection::new(SettingsTable::Terminal, "Shell profile", Icon::Terminal);
pub const FEATURES: SettingsSection =
    SettingsSection::new(SettingsTable::Named("gui.controls"), "Features", Icon::Terminal);
pub const FORWARDING: SettingsSection =
    SettingsSection::new(FEATURES.table, "Forwarding", Icon::Forward);
pub const SHORTCUTS: SettingsSection =
    SettingsSection::new(SettingsTable::Named("gui.controls.shortcuts"), "Keyboard shortcuts", Icon::Terminal);
pub const ABOUT: SettingsSection =
    SettingsSection::new(SettingsTable::About, "About Paxri", Icon::Info);
pub const RESET_APP: SettingSpec = SettingSpec::new(
    "",
    "Reset app settings",
    "Restore the default interface and terminal preferences.",
    "reset restore defaults appearance shortcuts keyboard controls zoom",
);

pub const X11_FORWARDING: SettingSpec = SettingSpec::new(
    "x11_forwarding",
    "X11 forwarding",
    "Show graphical programs from supported remote shells on this desktop.",
    "display X server VcXsrv XQuartz",
);
pub const SSH_AGENT_FORWARDING: SettingSpec = SettingSpec::new(
    "ssh_agent_forwarding",
    "SSH agent forwarding",
    "Let programs in supported remote shells request signatures from your local SSH agent.",
    "authentication SSH_AUTH_SOCK",
);

pub fn page_for(section: SettingsSection) -> SettingsSection {
    if [SESSIONS, SHELL_PROFILES, FEATURES, FORWARDING, SHORTCUTS].contains(&section) {
        return TERMINAL;
    }
    let table = section.table.top_level();
    [DEVICE, GATEWAY, PERMISSIONS, NETWORK, INTERFACE]
        .into_iter()
        .find(|page| page.table == table)
        .unwrap_or(SettingsSection { table, ..section })
}

pub const DEVICE_NAME: SettingSpec = SettingSpec::new(
    "device_name",
    "Device name",
    "",
    "computer name hostname identity",
);
pub const STARTUP: SettingSpec = SettingSpec::new(
    "startup",
    "Startup behavior",
    "“While the app is open” uses a private gateway until the last window closes. Resident modes share the gateway with the CLI.",
    "manual gui temporary login system boot sign-in",
);
pub const IPC_TRANSPORT: SettingSpec = SettingSpec::new(
    "ipc_transport",
    "Resident IPC transport",
    "Choose how local clients connect the next time the resident gateway starts.",
    "socket fifo named pipe",
);
pub const SESSION_KEEP_ALIVE: SettingSpec = SettingSpec::new(
    "session_keep_alive",
    "Session keep-alive",
    "How long this gateway keeps hosted terminal sessions running after a device disconnects.",
    "timeout expire ttl forever persistent idle disconnect",
);
pub const BACKGROUND_SERVICE: SettingSpec = SettingSpec::new(
    "background_service",
    "Background service",
    "Keep the gateway active in a foreground service when switching apps or closing the window.",
    "foreground daemon keep alive background persistent",
);
pub const SCREEN_OFF_KEEP_ALIVE: SettingSpec = SettingSpec::new(
    "screen_off_keep_alive",
    "Screen-off keep-alive",
    "Hold CPU and low-latency Wi-Fi locks while the gateway runs so turning off the screen does not drop connections.",
    "background sleep wake lock wifi screen off power",
);
pub const UPNP: SettingSpec = SettingSpec::new(
    "upnp",
    "Allow UPnP",
    "Allow UPnP router discovery and UDP port requests. PCP and NAT-PMP remain available.",
    "",
);
pub const PROXY_BYPASS: SettingSpec = SettingSpec::new(
    "allow_proxy_bypass", "Allow proxy and VPN bypass",
    "Compare the system route with available direct network paths and use the lower-latency route.",
    "physical lan proxy vpn bypass wifi ethernet cellular latency rtt",
);
pub const MULTI_INTERFACE: SettingSpec = SettingSpec::new(
    "allow_multi_interface",
    "Allow multiple network interfaces",
    "Use additional network interfaces such as Wi-Fi and cellular or multiple NICs for high-bandwidth auxiliary connections when the primary path is bottlenecked.",
    "multi nic multipath wifi cellular ethernet bandwidth offload auxiliary",
);
pub const RELAY: SettingSpec = SettingSpec::new(
    "relay_url",
    "Relay URL",
    "Leave blank to select a public relay automatically.",
    "custom server",
);
pub const NODE_DIRECTORIES: SettingSpec = SettingSpec::new(
    "directory_urls", "Node directories", "Select sources for available relay and TURN nodes.", "list source refresh expiry URL",
);
pub const TURN_NODES: SettingSpec = SettingSpec::new(
    "turn.urls", "TURN servers", "Use discovered servers automatically or select TURN URLs.", "relay transport udp tcp tls",
);
pub const RELAY_NODES: SettingSpec = SettingSpec::new(
    "relay_urls", "Relay nodes",
    "Use official and discovered relays automatically or select individual URLs.",
    "iroh private relay_url",
);
pub const TURN_ENABLED: SettingSpec = SettingSpec::new(
    "turn.enabled", "Allow TURN relay",
    "Try a TURN server when a direct connection is unavailable.", "candidate fallback",
);
pub const THEME: SettingSpec = SettingSpec::new(
    "appearance",
    "Theme",
    "Use the system appearance or choose a light or dark theme.",
    "",
);
pub const TAB_PLACEMENT: SettingSpec = SettingSpec::new(
    "tab_placement",
    "Tab bar position",
    "Show workspace tabs across the top or along the left of each window.",
    "layout sidebar vertical horizontal",
);
pub const SCHEME: SettingSpec = SettingSpec::new(
    "scheme",
    "Color scheme",
    "Choose the palette for terminal text and backgrounds.",
    "follow app light dark midnight",
);
pub const FONT_FAMILY: SettingSpec = SettingSpec::new(
    "font_family",
    "Font family",
    "Choose an installed monospaced font.",
    "typeface monospace text",
);
pub const LINE_HEIGHT: SettingSpec = SettingSpec::new(
    "line_height_ratio",
    "Line height",
    "Row height as a multiple of the font size. Default 1.2×.",
    "vertical spacing leading",
);
pub const CELL_WIDTH: SettingSpec = SettingSpec::new(
    "cell_width_ratio",
    "Cell width",
    "Column width as a multiple of the font size. Default 0.6×.",
    "horizontal letter spacing tracking",
);
pub const CURSOR_SHAPE: SettingSpec = SettingSpec::new(
    "cursor_shape",
    "Cursor shape",
    "Use this cursor shape throughout the terminal, including during text composition.",
    "block bar underline",
);
pub const CURSOR_BLINK: SettingSpec = SettingSpec::new(
    "blink_cursor",
    "Cursor blinking",
    "Use a steady or blinking terminal cursor.",
    "default",
);

pub const SHELL: SettingSpec = SettingSpec::new(
    "shell", "Default shell",
    "Used for new terminals on this device, including those opened by paired devices.",
    "command prompt powershell bash zsh fish busybox custom path executable",
);
pub const FONT_SIZE: SettingSpec = SettingSpec::new("font_size", "Font size", "Size of terminal text in pixels.", "text zoom");

pub const AUTO_CHECK: SettingSpec = SettingSpec::new(
    "auto_check", "Check for updates automatically",
    "Check GitHub on startup and every 24 hours.", "updates gui.updates.auto_check",
);
pub const AUTO_DOWNLOAD: SettingSpec = SettingSpec::new(
    "auto_download", "Download updates automatically",
    "Ask before installing an update.", "updates gui.updates.auto_download",
);
pub const UPDATE_CHANNEL: SettingSpec = SettingSpec::new(
    "channel", "Update channel", "Dev builds include changes still in testing.",
    "stable dev development preview gui.updates.channel",
);
