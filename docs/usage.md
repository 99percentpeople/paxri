# Using Paxri

[Install Paxri](installation.md) on both computers. Start with the [quick start](../README.md#get-started) to pair them. On a computer without a desktop, run `paxri pair listen` and approve the second device at the prompt.

## Pairing and revocation

Only approve a trusted device. By default it can access the host’s shell, files and network. You can restrict [device permissions](#device-permissions) before pairing. To pair on Android, tap **+** in **Devices**. Choose **Scan QR code**, **Choose QR image** in the scanner, or **Enter pairing code**.

| Where | Command | Result |
| --- | --- | --- |
| First computer | `paxri pair code` | Prints the current invitation |
| First computer | `paxri pair listen` | Prints the invitation and asks whether to approve the requesting device |
| First computer | `paxri pair qr` | Displays the current invitation as a QR code for Android |
| Second computer | `paxri pair join "PAIRING_CODE"` | Sends an approval request |
| Second computer, one-shot CLI | `paxri --oneshot pair join "PAIRING_CODE"` | Waits for approval, saves the peer, and exits |
| Second computer | `paxri pair cancel` | Withdraws a request that is waiting for approval |
| First computer | `paxri pair status` | Lists the requesting device and its short ID |
| First computer | `paxri pair accept DEVICE_ID` | Saves the pairing on both devices (accepts a full ID or unique short prefix) |
| Either computer | `paxri pair remove DEVICE` | Revokes local access immediately and requests confirmation from the other gateway |
| Either computer | `paxri status` | Lists peers, short IDs, streams, and forwarding rules |

For a small terminal, save the QR image with `paxri pair qr --svg > pairing.svg` and open it in a browser. Each code is valid for 60 seconds. For a fresh terminal QR or text invitation, run `paxri pair qr` or `paxri pair code` again. Restarting the same profile with the same device key restores the code and its original expiry. A request received in time can still be approved after the code changes. Use `paxri pair refresh` to replace the code immediately and dismiss pending approvals.

Run `paxri --oneshot pair listen` to issue an invitation from a terminal without a resident gateway. Copy the printed code to the other device. The listener shows the requesting device’s name and public ID. Enter `yes` to approve it. By default the command exits after the first approval. `--max-devices 3` waits for three distinct approvals, `--timeout 90` limits the wait to 90 seconds, and Ctrl+C stops listening. `--auto-accept` grants access to devices that present the current invitation without prompting. New codes print on stdout as they rotate. Prompts and results go to stderr.

`paxri pair accept` and `paxri pair decline` accept a full public ID or a unique hexadecimal prefix of at least four characters. Peer commands accept the displayed device name, the full public ID, or a unique hexadecimal prefix of at least four characters.

Desktop and Android wait up to two minutes for approval. Canceling or reaching the deadline withdraws that request, including an approval the other device has just saved. On Android, tapping **Cancel** removes the request from the device list immediately. You can pair again with a fresh request.

To unpair in the desktop app, open **Devices**, select the device, and choose **Unpair device**. Desktop and Android revoke access and remove the device from the list as soon as the local change is saved, even if the other device is offline. Unpairing also removes local aliases and forwarding rules for that identity. Pairing again requires a new approval.

The gateway tries to notify the other device in the background for up to two minutes. You can inspect these notifications in the `pairing.pending_unpairs` field of `paxri status --json`. Restarting the gateway preserves the original deadline. At expiry the gateway deletes the notification. A device that stayed offline may still list this device, but its old pairing cannot grant it access here. A restored local pairing takes precedence over an old outgoing notice.

## Device permissions

On the computer you want to protect, open **Settings → Permissions**. Turn off **Command execution** to block interactive shells, remote commands and file transfers. Turn off **Port forwarding** to block TCP and UDP access, reverse listeners and management of forwarding rules. On Android, **Remote terminal** controls access to the phone’s interactive shell. It is off by default.

To allow one computer to open a terminal on your phone, open **Devices** on the phone, select the paired computer, enable **Custom permissions** and turn on **Remote terminal**. On the computer, select the phone and choose **New session**, or run `paxri shell <phone>` with the phone’s name or ID. Only grant this to a trusted device. The shell can read and change Paxri’s private files, including its configuration and device key. Android does not host `paxri exec`, file transfers, X11 or SSH agent forwarding.

Devices inherit the global settings by default. Open **Devices** and select a device. When **Custom permissions** is off, the switches below it are read-only and reflect changes to the global settings. The link under the switch label opens **Settings → Permissions**.

Turn on **Custom permissions** to edit the switches for this device. They start with the current global values. Later changes to global settings leave the device’s custom values intact. Turn off **Custom permissions** to remove the overrides and follow global settings again.

For an allowlist, turn a permission off globally and enable it on trusted devices. For a blocklist, leave it on globally and turn it off on the selected devices. These commands allow commands only for `home` on a profile without other exceptions, inspect its settings and then restore inheritance.

```sh
paxri permissions --commands deny
paxri permissions --peer home --commands allow
paxri permissions --peer home
paxri permissions --peer home --inherit
```

Use `--port-forwarding allow` or `--port-forwarding deny` for forwarding. Changes apply immediately. Revoking access closes affected streams and hosted shells, including detached sessions. Blocked forwarding rules stay saved. Granting access restores listeners that were active before the change. Paused rules remain paused until resumed or the gateway restarts.

**Command execution grants the shell account’s access.** A program running in that account may reach network services directly or change settings the account can write. Disable both permissions for a paired device that should have neither kind of access. Unpair it to remove its identity and rules.

## Terminal sessions

The examples use a device named `home`. Substitute the name or short ID printed by `paxri status`.

```sh
paxri status home --check
paxri shell home
paxri exec home -- vim "notes from today.txt"
paxri exec home -c 'uname -s && uptime'
paxri exec --pipe home -- cat image.png > copy.png
paxri cp build.zip home:Downloads/
paxri cp -rp home:projects/demo ./backups/
```

**Local terminal.** Open **Sessions** and select **New session**. Choose **This device** if the menu appears. The desktop tab bar also has a **+** button. No pairing is required. In the CLI, use `paxri shell`, `paxri shell --list` and `paxri shell --attach 1` to start, list and resume local shells. These sessions belong to the local gateway. A remote device has a separate session list.

Android starts `/system/bin/sh` in `files/home` under the app’s Android account. Both local and remote shells have the app’s permissions. They have no root or ADB privileges. The embedded gateway must stay running to keep these shells alive.

**Terminal.** The desktop gateway starts a native PTY under a regular account. See [gateway startup](installation.md#desktop-and-per-user-gateway) for elevated services. Windows prefers PowerShell 7 and falls back to Windows PowerShell 5.1. On Unix it uses the account’s shell. `exec` preserves terminal input, resize events, and the remote exit status. Captured output can contain both output streams and terminal escape sequences. A redirected session starts at 80 columns by 24 rows. An unprivileged gateway can host terminal and file sessions.

**Resume a shell.** Run `paxri shell home --list` to see shells started from this device, including desktop tabs. Run `paxri shell home --attach 2` to take over shell 2 with its recent output and working directory. Use the full ID from the list if two sessions have the same number. To detach in the CLI, press Enter, then type `~.` at the beginning of the line. Type `~~` to send a literal leading tilde. Running `exit` ends the shell.

Open **Sessions** to search by title, device or session number. Closing a terminal tab leaves the shell running. Choose **End session** to stop it. Rename a session to keep a custom title, or clear the name to follow the terminal title again.

After a peer disconnection, the hosting gateway keeps the shell for five minutes by default. Adjust **Settings → Gateway → Session keep-alive** on the host. Stopping the hosting gateway ends the shell.

### Keyboard and clipboard

In a desktop terminal, right-click to copy a local selection and clear it. With no local selection, a program that captures the mouse receives the right-click and can copy its own selection. In an ordinary shell, right-click pastes. Hold Shift while dragging or right-clicking to use local selection and paste inside a mouse-aware program. The default paste shortcut is Ctrl+Shift+V on Windows and Linux, or Cmd+V on macOS. With the default bindings, Ctrl+V on Windows goes to the remote terminal.

Terminal programs can copy text to the desktop or Android clipboard using OSC 52. The client applies clipboard writes from the active terminal’s live output. Clipboard reads and clipboard writes in replayed session history are ignored.

In **Settings → Terminal controls**, **Features** includes **Remote clipboard writes**, which lets programs in the active terminal copy text to this device. Scroll to **Keyboard shortcuts** on desktop or tap it on Android to change the hardware shortcuts for copy, paste, zoom in, zoom out, and reset zoom. Select the current binding and press the desired keys together to save it. Esc cancels recording. The menu beside each binding can restore its platform default or disable the shortcut. **Copy** copies the local selection. With no selection, the key follows normal terminal input handling. On Android, **Choose keys on screen** in the binding menu lets you select modifiers and a key by touch. **Terminal keys** opens the on-screen key editor.

In **Settings → Interface → Terminal**, change **Font size** to resize both text and cells. For example, at 20 px the default grid is 12 px wide and 24 px tall per cell. Adjust **Line height** and **Cell width** in steps of 0.05× or enter a decimal. Clear a field to restore its default.

With the terminal focused, the default zoom shortcuts are **Ctrl++** or **Ctrl+=** to zoom in, **Ctrl+-** to zoom out, and **Ctrl+0** to return to the configured size. On macOS, Command also works. Pinch with two fingers on a touchscreen to zoom the terminal. Text, column width, and line height scale together, including custom ratios. Bold text uses the same column spacing as regular text, so shell completion lists stay aligned. The remote shell receives the new row and column counts. Window titles, tabs and the rest of the interface use the system display scale. Android also respects the system text size.

**Links and bell.** Hold Ctrl (Command on macOS) and click a URL or OSC 8 hyperlink in a desktop terminal to open it. On Android, tap a link to open or copy it. Only `http`, `https` and `mailto` links open. When a program rings the terminal bell, the desktop plays the system alert sound and briefly shows a bell icon on the tab. Android plays the notification sound. Turn either feature off with **Clickable links** or **Terminal bell** in **Settings → Terminal controls** (`clickable_links` and `terminal_bell` in `[gui.controls]`).

Inside a terminal hosted by a gateway with shared IPC, `paxri status` queries that gateway. From the initiating computer, `paxri exec home -- paxri status` does the same. Keep the CLI beside the gateway executable. To add commands for this device, put executables in `tools/bin/` beside its `config.toml`. [Session tools and examples](installation.md#remote-terminal-tools)

### X11 and SSH agent forwarding

**Forward a display or SSH agent.** On Windows, Linux or macOS, open **Settings → Terminal controls → Features** and enable **X11 forwarding**, **SSH agent forwarding**, or both. Both switches default to off. Open a new terminal on a connected Unix peer to use the selected features. Run `xmessage -center "Hello from paxri"` to open a window on your desktop, or `ssh-add -l` to list keys from your local agent. CLI sessions select forwarding per invocation with `-X` and `-A` (`--agent`).

```sh
paxri shell -AX home
# After detaching, find the session number and resume it with both forwards.
paxri shell home --list
paxri shell -AX home --attach 1
```

On Windows, install VcXsrv before opening an X11 terminal. With `DISPLAY` unset, paxri starts a private multiwindow VcXsrv for the attachment and closes it when the attachment ends. An explicit `DISPLAY` such as `127.0.0.1:0.0` selects your running, authenticated local X server. On Unix the initiating desktop supplies `DISPLAY` and `xauth`. The X server must support untrusted authorization. The remote host can be headless. New X11 connections are authorized for 20 minutes per attachment.

Agent forwarding uses a running agent on your desktop. On Windows, paxri uses the standard OpenSSH agent pipe by default. Set `SSH_AUTH_SOCK` to a local `\\.\pipe\NAME` to select another compatible agent. On Linux and macOS, `SSH_AUTH_SOCK` selects the Unix socket. Programs running as the remote gateway user can request signatures while the attachment is active, for example when running `git fetch` with an SSH remote. The local agent applies its key constraints. Key management stays local.

Choose forwarding options when creating the shell. Detaching, losing the connection, or another viewer taking over closes the forwarded connections. When the desktop resumes a shell, it enables the features selected in Settings that the shell was created with. In the CLI, repeat the options you want to enable from the original set. A plain CLI attachment leaves the forwarding routes disabled. Restart any X11 programs whose display connection closed.

### Scripts and binary output

Use `paxri exec --pipe PEER -- PROGRAM [ARG ...]` to run a noninteractive program available to the remote shell account. It streams stdin, stdout and stderr separately, forwards stdin EOF, and returns the remote exit code. Both gateways must support this mode. Use a binary-safe caller when capturing a file. [Example](installation.md#remote-terminal-tools)

```sh
printf 'one\ntwo\n' | paxri exec --pipe home -- gzip -c > lines.gz
paxri exec --pipe home -- python3 -c 'import sys; print(sys.version)'
```

When the caller finishes writing stdin, the remote program can finish processing and return its output. When the caller disconnects, the gateway closes stdin. On Unix it also sends `SIGTERM` to the command’s process group. The gateway releases the session when cleanup finishes and stops any remaining processes after ten seconds. Each program determines what it saves on interruption.

With rsync installed on both computers, use paxri as its remote shell. Repeat the same command after Ctrl+C to reuse data saved in the destination’s partial directory.

```sh
rsync -s --partial-dir=.rsync-partial -e 'paxri exec --pipe' build.zip home:Downloads/
rsync -s --partial-dir=.rsync-partial -e 'paxri exec --pipe' home:Downloads/build.zip ./
```

### One-shot commands

**Temporary gateway.** Choose **Settings → Gateway → Startup behavior → While the app is open** to run a private gateway over named pipes. Devices, pairing, terminals and forwarding stay available until the last desktop window closes. The CLI can run its own gateway for a single command with `--oneshot`. Each device key has one owner at a time. Choose a resident startup mode to share a gateway between the GUI and CLI. To pair a new profile and reuse it from a script, run these commands on the computer receiving the code.

```sh
paxri --oneshot --profile ./travel/config.toml pair join "PAIRING_CODE"
paxri --oneshot --profile ./travel/config.toml exec --pipe home -- uname -s
paxri --oneshot --profile ./travel/config.toml connect home 22
```

The issuer runs `paxri pair code` and approves the request with `paxri pair accept DEVICE_ID` or in the app. The joining CLI creates the profile and its sibling `device.key` on first use. Approval prints the saved peer alias (here, `home`). Press Ctrl+C while waiting to withdraw the request. A running gateway has exclusive use of that key. Omit `--oneshot` to use a running resident gateway.

## Copy files

`paxri cp` transfers in either direction. `peer:path` is relative to the gateway user’s home directory unless the path is absolute. Use `-r` for directories, `-p` for timestamps and supported Unix permission bits, `-n` to skip existing files, `-v` for per-file reporting, and `-q` for errors only. Multiple sources require an existing destination directory. An interrupted file keeps its previous contents. Completed files in the same transfer remain on disk.

```sh
paxri cp build.zip home:Downloads/
paxri cp -rp home:projects/demo ./backups/
paxri cp -n photo.jpg home:Pictures/
```

## Port forwarding

In **Devices → Port forwarding**, choose **Add rule**, select a paired device, choose **TCP**, **UDP** or **TCP + UDP** under **Protocol**, and enter the listening port and target. The rule name is optional. Bare ports use IPv4 loopback. TCP targets also try IPv6 loopback if IPv4 refuses the connection. **Forward** opens a new listening port on this computer to reach an existing service on the peer. **Reverse** opens a new listening port on the peer to reach an existing service on this computer.

```sh
paxri forward add web --peer home --listen 8080 --target 3000
paxri forward add preview --peer home --remote --listen 9000 --target 5000
paxri forward add dns --protocol both --peer home --listen 1053 --target 53
paxri forward edit web --name app --peer home --listen 8080 --target 3000
paxri forward list
```

Open `http://127.0.0.1:8080` locally to reach port 3000 on `home`. The reverse rule listens on `home` and reaches port 5000 here. The DNS rule forwards TCP and UDP on the same port. Use `--protocol udp` for UDP alone. Editing without `--protocol` preserves the existing protocol.

A rule belongs to the gateway that created it. Both devices can edit, pause, resume or remove it. To pause a rule owned by another device, run `paxri forward pause web --owner laptop`. Locally stored rules remain visible when the peer is offline. Refresh the list after a lost reply before repeating a change.

## Connection details

In **Devices**, select a peer to inspect streams, standby routes and the last minute of upload, download and latency. Choose **Reconnect** to check reachability again. Open **Network status → Nodes** to compare routes or **Logs** to filter recent events by device. See [connectivity](connectivity.md) for network settings and troubleshooting.

## Android CLI

Open **Sessions → New session → This device** on Android. The shell starts in Paxri’s private home directory. The bundled CLI shares the app’s identity, paired devices and live connections. Use the short ID from `paxri status` in place of `abcd1234`.

```sh
paxri status
paxri shell abcd1234
paxri exec abcd1234 -- uname -a
paxri cp abcd1234:/tmp/report.txt ./
paxri forward list
```

Use `paxri shell --list` for the phone’s local sessions. The phone can initiate file transfers, commands and TCP connections to peers that permit them. Use `forward --owner` to manage existing peer-owned rules. Use the app for pairing, permissions and gateway controls. Android does not start a separate gateway or host persistent CLI forwarding rules.

**Remote terminal** grants the same shell access, including use of the phone’s CLI and its paired connections. Each destination applies its permissions for the phone. Enable this only for a device you trust with that access.

## Android controls

Tap the terminal to open the keyboard. Drag to scroll or pinch to zoom. Hold a modifier or tap it to latch it for the next key. Press Back to return to the session list.

The terminal toolbar stays below the terminal as you move or resize a floating window. If the keys do not fit when the keyboard opens, scroll the toolbar vertically. The toolbar slides down when you leave the terminal. Preview and customize the same keys in **Settings → Terminal controls → Terminal keys**.

Use **Settings → Gateway → Background service** to keep the embedded gateway running after leaving the app. **Screen-off keep-alive** holds CPU and Wi-Fi locks while running. See [Android configuration](configuration.md#android) for storage and keyboard settings.

If Android closes the window while the gateway stays running, reopening Paxri returns to the active terminal. Paxri waits for the device to reconnect if needed. It can only reattach while the remote host still has that session. It never creates a replacement shell automatically. Leaving the terminal with **Back** clears this shortcut. After a gateway or app process restart, use **Sessions** to resume shells still running on another device.

## Updates

When a new version is available, a download icon appears in the desktop title bar or on Android’s main screens. Select it to download, verify and install the update. The desktop app restarts automatically. Android may ask for confirmation.

A ring fills around the arrow as the download progresses. Hover over the ring on desktop or open **Settings → About Paxri** to see the percentage. With active terminal tabs, select **Close tabs and update** to continue or **Cancel** to keep working. Other gateway sessions and transfers can still block a desktop update. Select the circular arrow to retry. The verified package stays available until you change channels or quit.

For a manual check, open **Settings → About Paxri** and select the circular arrow beside the installed version. Select the download icon on this page to download and install the update. See [Upgrading](installation.md#upgrading) for permissions and manual installation.

**Update channel** defaults to **Stable**. Choose **Dev** for development builds from `main`. Each channel checks only its own signed update list. Changing channels discards a pending download. Switching back waits for a newer stable version. Automatic checks run shortly after startup and daily while the app stays open. Turn on **Download updates automatically** to fetch the package in advance. Background downloads wait for you to select the circular arrow to install.

## Reset app settings

In the separate **Reset app settings** card under **Settings → About Paxri**, choose **Reset…**. Confirm with **Reset settings** to restore the default theme, tab position, terminal display, zoom, shortcuts and controls. This also resets the Android keyboard toolbar. Remote clipboard access and clickable links are enabled by default.

Your device name, keys, pairings, forwarding rules, gateway and network settings stay unchanged.
