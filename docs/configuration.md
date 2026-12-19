# Configuration

The CLI and desktop app share a profile. See [installation](installation.md#desktop-and-per-user-gateway) for default directories and upgrade steps. Run `paxri config check FILE` before starting a gateway with an edited profile.

## Settings

**Settings → About Paxri → Reset…** removes the `[gui]` table and its subtables after confirmation. This includes terminal appearance, shortcuts and Android keyboard settings. The default shell in `[gateway]`, other tables and the device key are preserved.

Each computer owns one version 1 TOML file. For a working pair of device configurations, start with [home.toml](../examples/home.toml) and [laptop.toml](../examples/laptop.toml). Replace the example Ed25519 public keys with your devices’ keys or pair interactively. `paxri config check FILE` validates a file locally.

Network settings belong in `[network]` and `[network.turn]`. Existing profiles using `[native]` and `[native.turn]` remain readable. Saving a network setting renames the table and keeps its other values and comments. Use one table name per profile. Older builds that share the file still require `[native]`.

| Key | Meaning |
| --- | --- |
| `version` | Integer `1` |
| `device_name` | Display name, defaulting to the computer name |
| `peers.<alias>.pairing_id` | Approval request ID for pairings established by two gateways with unpair support |
| `gateway.ipc_transport` | Resident Unix IPC transport, `socket` (default) or `fifo`. Takes effect on the next start |
| `gateway.startup` | `manual`, `gui`, `temporary`, `login`, or `system`. Use the GUI or CLI to also update OS registration |
| `gateway.shell` | Interactive shell for new local and paired sessions. `default` uses the platform default. Unix supports `sh`, `bash`, `zsh`, `fish`, `dash` and `mksh`. Android uses `default` for system sh and also supports `busybox` for BusyBox sh and `termux` for the [Termux login shell](usage.md#termux-on-android). Windows supports `pwsh`, `powershell` and `cmd`. You can also set an absolute executable path such as `'/opt/my shell/bin/bash'` or `'C:\Program Files\PowerShell\7\pwsh.exe'`. Interactive sessions fall back to the platform default if the shell is unavailable. On Android this setting also selects the execution environment for `exec` and `exec --pipe`. A Termux launch failure stops the command |
| `gateway.shell_profiles` | Table of unique profile names and absolute shell paths. For example, set `Work = '/opt/bin/zsh'` under `[gateway.shell_profiles]`. The active profile has the same path as `gateway.shell` |
| `gateway.session_keep_alive` | How long hosted terminal sessions survive after their device disconnects: `5m` (default), `30m`, `1h`, `6h`, `24h`, or `forever`. Changes apply to running sessions |
| `gateway.background_service` | Keep the embedded mobile gateway running in a foreground service when switching apps or closing the window (default `true`) |
| `gateway.screen_off_keep_alive` | Hold CPU and low-latency Wi-Fi locks while the embedded mobile gateway runs so screen-off does not drop connections (default `true`) |
| `gateway.limits.max_peers` | Maximum paired devices allowed when adding new pairings (default `64`, range `1`–`256`) |
| `gateway.limits.max_terminal_sessions` | Maximum concurrent hosted terminal and command sessions (default `16`, range `1`–`128`; takes effect on gateway restart) |
| `gateway.limits.max_forwards` | Maximum total listen ports when adding or expanding rules (default `64`, range `1`–`256`) |
| `gateway.limits.max_forwards_per_peer` | Maximum total listen ports for one paired device when it adds or expands rules remotely, capped by `max_forwards` (default `32`, range `1`–`256`) |
| `gateway.limits.max_reverse_listeners` | Maximum active peer-requested TCP and UDP listeners accepted on type 4 streams (default `64`, range `1`–`256`; takes effect on gateway restart) |
| `gateway.limits.max_concurrent_streams` | Maximum concurrent application streams per direction (default `256`, range `1`–`1024`; takes effect on gateway restart) |
| `gui.controls.shortcuts.copy` | Custom copy shortcut, for example `"Ctrl+K"` |
| `gui.controls.remote_clipboard`, `clickable_links`, `terminal_bell` | Allow OSC 52 clipboard writes, open terminal links, and play the terminal bell. All default to `true` |
| `gui.controls.x11_forwarding`, `gui.controls.ssh_agent_forwarding` | Enable display or SSH agent forwarding when opening a desktop terminal on a capable peer. Both default to `false`. The CLI enables forwarding per invocation with `-X` and `-A`. |
| `gui.updates.auto_check` | Check GitHub at startup and every 24 hours (default `true`) |
| `gui.updates.auto_download` | Download and verify updates in the background. Installation waits for your action (default `false`) |
| `gui.updates.channel` | `"stable"` (default) for official releases or `"dev"` for development builds |
| `gui.appearance` | `system` (default), `light`, or `dark` |
| `gui.tab_placement` | Position of the workspace tab bar in all windows, `top` (default) or `left` |
| `gui.terminal.scheme` | `follow-app` (default), `light`, `dark`, or `midnight` |
| `gui.terminal.font_size` | Base font size on desktop and Android in logical pixels (default `15`, range `8`–`30`) |
| `gui.terminal.line_height_ratio` | Row height as a multiple of the font size (default `1.2`, range `0.25`–`5`) |
| `gui.terminal.cell_width_ratio` | Column width as a multiple of the font size (default `0.6`, range `0.4`–`1.5`) |
| `gui.terminal.zoom` | Initial terminal scale from 0.5 to 2.0 (default 1.0). Android saves pinch and keyboard zoom here |
| `gui.terminal.cursor_shape`, `blink_cursor` | `underline` (default), `bar`, or `block`. Blinking defaults to false |
| `network.directory_urls` | Directory source URLs. Omit to use the paxri Worker. An empty array disables fetching. |
| `network.relay_urls` | Up to 64 distinct HTTP(S) relay URLs without embedded credentials or fragments. Omit to use official and discovered nodes. An empty array disables native relays. Use HTTPS for public deployments. |
| `network.relay_url` | Existing single-relay setting. Use one of these two keys per profile. |
| `network.upnp` | Allow UPnP discovery and UDP mappings on the default router (desktop default `true`, Android default `false`). PCP and NAT-PMP remain enabled |
| `network.allow_proxy_bypass` | Compare the system route and available non-VPN routes by RTT. Defaults to false. Reads the older `lan_port_mapping` key |
| `network.allow_multi_interface` | Use a [second network interface](connectivity.md#multiple-network-interfaces) for sustained transfers when both peers enable it. Defaults to false. |
| `network.turn.urls` | Optional pinned TURN URIs. An empty array disables TURN. Omit to follow the selected directories. |
| `network.turn.enabled` | Allow TURN candidates from either paired gateway (default `true`). `--no-relay` disables them. |
| `permissions.android_shell` | Allow paired devices to open interactive shells and run single commands on Android, including Termux when set up (default `false`). Older `termux` permission keys are ignored. |
| `permissions.commands` | On desktop, allow paired devices to open shells, execute commands and transfer files (default `true`) |
| `permissions.port_forwarding` | Allow TCP and UDP forwarding, reverse listeners and rule management (default `true`) |
| `peers.<alias>.permissions` | Device-specific `commands`, `android_shell` and `port_forwarding` values. Omitted values inherit the global defaults. |
| `peers.<alias>.endpoint_id`, `ticket` | 64 hex digits identifying the device and an optional user-supplied bootstrap ticket |
| `forwards.<id>.name` | Optional display label (duplicates allowed; omitted when unnamed) |
| `forwards.<id>.listen`, `direction` | Listen address and `local` (default) or `remote` |
| `forwards.<id>.peer` | Paired device that owns the other end |
| `forwards.<id>.protocol` | `tcp` (default), `udp` or `both` |
| `forwards.<id>.target` | Destination host and ports, or loopback ports |

Paxri ignores the retired pixel settings `line_height` and `letter_spacing`. A missing `line_height_ratio` uses 1.2 and a missing `cell_width_ratio` uses 0.6. Changing the font size leaves both ratios unchanged.

## Device permissions

The following profile denies both services globally and allows the paired device `laptop` to forward ports. Replace the example key with the full device ID.

```toml
version = 1

[permissions]
commands = false
port_forwarding = false

[peers.laptop]
endpoint_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"

[peers.laptop.permissions]
commands = false
port_forwarding = true
```

Remove `[peers.laptop.permissions]` and its values to restore global inheritance. All aliases of a device share one policy. Conflicting settings for the same public key fail validation. Unpairing removes its custom permissions. Use [the CLI or settings](usage.md#device-permissions) for live changes. Restart the gateway after editing TOML by hand. Older gateways with a strict configuration schema cannot load profiles containing the new tables.

## State and migration

The gateway stores learned addresses, device details and last connection changes in `peer_state`, local UDP port hints in `local_transport`, and queued notifications in `pending_unpairs`. These tables live in the SQLite database `state.db` beside the profile. Profiles in the same directory have separate rows keyed by their TOML filenames. Each cached peer must match a configured endpoint and its pairing generation. Only the TOML configuration grants access. Renaming the default profile from `node.toml` to `config.toml` moves its rows, including `pairing_invitations` and pending `profile_edits`, in one SQLite transaction. A migration marker lets a restart finish moving the files.

Desktop and Android use the same database format. On first open, an existing profile moves its observations and pending notices out of TOML and discards any legacy TOML invitation token. Previous JSON state files are removed after their data is committed to SQLite. Recovery checks the grants before importing an interrupted edit. Explicit bootstrap tickets remain in the profile.

## Forwarding rules

A listener can bind to loopback, a particular interface, `0.0.0.0` or `[::]`. A bare port or list uses IPv4 loopback. Listen port `0` asks the OS for an available port and must appear alone. Each listening host enforces unique non-zero listen ports per protocol. Target ports can repeat.

Specify both `listen` and `target` in the file. When you [add a rule](usage.md#port-forwarding) in the app or CLI and omit one side, Paxri fills it in before saving. Use one address per side and separate ports or inclusive ranges with commas. The two lists must have the same length after expansion. Paxri matches ports in order, without sorting them.

```toml
[forwards.apps]
peer = "home"
listen = "127.0.0.1:8000-8002,9000"
target = "[::1]:3000-3002,5000"
protocol = "both"
```

This is one rule with four port mappings. It counts as four ports against the forwarding limits. For reverse rules the listening peer also applies `max_reverse_listeners` to each socket, two per port for `both`. Update the gateway that stores the rule before using lists or ranges. Older versions cannot load a profile containing them.

Both endpoints can manage a forwarding rule. The creating gateway stores each rule under a unique key in `[forwards.<id>]` (auto-generated as 8 hex digits when created from the GUI or Android) with an optional, non-unique `name` display label. Use `paxri forward list` to see the rule ID, display name, storage owner, protocol, direction from this device, actual bound port, target and state.

The configuration reader rejects the retired `[services]` and `[port_access]` tables, the peer fields `ssh`, `allow_terminal` and `ports`, and `gui.controls.copy_selection_on_ctrl_c`. Remove these entries before starting the gateway. Forwarding rules use `target` for the destination address. Terminal copy bindings belong in `[gui.controls.shortcuts]`.

## Connection status

The local `paxri status --json` response includes `relays.configured` for the saved selection and `relays.nodes` for the running gateway. Each node reports its URL, connection flag, last probe time in Unix milliseconds, and minimum RTT in milliseconds. A completed probe with a null RTT failed. Older gateways omit `relays`. Each physical peer connection can include `path_candidates`, the snapshot of its open QUIC paths. Each entry has `kind`, `address`, `selected` and end-to-end `rtt_ms`. Direct paths can include `direct_route` (system or bypass) and `local_ip`. TURN paths can include the local carrier URI in `turn_url`. The existing connection-level `path`, `address` and `rtt_ms` still describe the selected path. Older gateways omit the candidate list.

## Android

Android uses the same `config.toml` format as desktop. Its private `files/config.toml` holds the device name, pairing grants, forwarding rules, network settings and interface preferences. Both clients save learned addresses, device history and pending unpair notifications in a SQLite database named `state.db` alongside the configuration. Reading status or rotating a pairing code leaves the configuration file untouched. On upgrade Android adopts the existing `files/node.toml` and its state. On first install it creates `files/config.toml` with the default settings. Devices paired only in the old `peers.json` must be paired again. The identity key stays in `files/device.key`.

In **Settings → Terminal → Terminal keys**, edit each row as a comma-separated list. The preview updates as you type. Add or remove individual keys in the text field. Use **Add row** for a new row or tap the trash icon beside a row to delete it. Use `Comma` for a literal comma. Key vibration, height steps and row removal apply immediately to open sessions. Text fields save when you finish editing or leave the page. **Restore defaults** restores the two default rows at 40 dp, with ↑ above ↓ and PgUp above PgDn. The `gui.keybar.rows` array contains one inner array per row.

```toml
[gui.keybar]
row_height = 40
haptics = "standard"
rows = [
  ["Esc", "Tab", "Ctrl", "Alt", "Home", "Up", "End", "PageUp"],
  ["Keys", "Shift", "Backspace", "Enter", "Left", "Down", "Right", "PageDown"],
]
```
