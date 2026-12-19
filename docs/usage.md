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

`paxri pair accept` and `paxri pair decline` accept a full public ID or a unique hexadecimal prefix of at least four characters. Peer commands accept the saved alias, the full public ID, a unique hexadecimal prefix of at least four characters, or a unique device name. Exact aliases take precedence. Names made up of four or more hexadecimal digits are treated as IDs unless they are saved aliases.

`paxri status` and `paxri forward list` show the last reported device name when available. If the name matches another alias or looks like an ID, the list keeps the saved alias. For duplicate names, use the short ID. Run `paxri status "My phone"` to see the name, alias and full ID. Use a saved alias or full ID in scripts because devices can change their names.

Desktop and Android wait up to two minutes for approval. Canceling or reaching the deadline withdraws that request, including an approval the other device has just saved. On Android, tapping **Cancel** removes the request from the device list immediately. You can pair again with a fresh request.

To unpair in the desktop app, open **Devices**, select the device, and choose **Unpair device**. Desktop and Android revoke access and remove the device from the list as soon as the local change is saved, even if the other device is offline. Unpairing also removes local aliases and forwarding rules for that identity. Pairing again requires a new approval.

The gateway tries to notify the other device in the background for up to two minutes. You can inspect these notifications in the `pairing.pending_unpairs` field of `paxri status --json`. Restarting the gateway preserves the original deadline. At expiry the gateway deletes the notification. A device that stayed offline may still list this device, but its old pairing cannot grant it access here. A restored local pairing takes precedence over an old outgoing notice.

## Device permissions

On the computer you want to protect, open **Settings → Permissions**. Turn off **Command execution** to block interactive shells, remote commands and file transfers. Turn off **Port forwarding** to block TCP and UDP access, reverse listeners and management of forwarding rules. On Android, **Remote terminal** controls access to the phone’s interactive shells and single commands. It is off by default.

To allow one computer to open a terminal on your phone, open **Devices** on the phone, select the paired computer, enable **Custom permissions** and turn on **Remote terminal**. On the computer, select the phone and choose **New session**, or run `paxri shell <phone>` with the phone’s name or ID. Only grant this to a trusted device. The built-in shell runs with Paxri’s app privileges. It can read and change the configuration, replace the device key reference and use the running gateway. Keystore protection does not isolate the gateway from that shell. Android accepts `paxri shell`, `paxri exec` and `paxri exec --pipe`. Interactive shells support [X11 and SSH agent forwarding](#x11-and-ssh-agent-forwarding). Android cannot host `paxri cp`.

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

**Choose a shell for one session.** Run `paxri shell --list-shells` to see the local choices. Add a peer name to query that device. The first column gives the value for `--shell`. An asterisk marks the host preference. The same commands work in the Android app’s terminal.

```sh
paxri shell --shell /bin/bash
paxri shell home --list-shells
paxri shell home --shell Work
paxri shell home --shell "/opt/my shell/bin/zsh"
paxri shell laptop --shell pwsh
```

The host resolves the selector and checks the executable. Built-in names such as `bash` take precedence over profile names. Use `profile:bash` for a profile named `bash`. Use `--shell default` for the platform default or omit `--shell` for the configured preference. On Android, `sh` also selects the system shell. An unknown or unavailable selection fails before a session starts. Both gateways need shell selection support for remote requests.

An override applies only to the new session. Resume it with `--attach` and its session ID. Use `--list` for sessions and `--list-shells` for shell choices. Neither listing starts a session.

**Default shell.** On the host, open **Settings → Terminal → Sessions → Default shell**. Choose an installed shell for new local and paired sessions. The host falls back to its default if the selected shell is removed. Reconnecting keeps the original process. Desktop shell selection does not affect `paxri exec`. On Android, the default determines where commands run.

Opening the menu refreshes the list. Paxri checks common install locations and looks for known shells on `PATH`. Unix also checks `SHELL` and desktop Unix checks `/etc/shells`. Select **Custom path…** to enter the absolute path to a trusted executable. Include spaces as written and omit quotes and arguments. Windows requires an `.exe` file. Paxri checks the file without running it. Select **Save** on desktop or tap the checkmark in the top bar on Android to add the path to **Shell profiles** and select it. Choose **Cancel** on desktop or go back on Android to keep the previous setting.

**Shell profiles.** Open **Settings → Terminal → Shell profiles**. Select **+** next to the **Shell profiles** heading to save a shell without switching to it. An empty list shows **No shell profiles yet** inside a dashed outline. The **+** button stays beside the heading. Add and edit actions open a dialog on desktop and a separate page on Android. Enter a name and an absolute path. On desktop, select **Save**. On Android, **Profile name** and **Shell path** appear in separate rows. Check the validation message below the card and tap the checkmark in the top bar to save. A blank name uses the file name. Each name and path must be unique. Use the pencil to rename a profile or change its path. A **Default** label marks the active profile. Editing its path also changes the default for new sessions. Select the trash icon and confirm **Delete** to remove a profile. Removing the active profile restores the system default. Deleting a profile leaves the executable on disk and keeps existing sessions running. Automatically detected shells can still appear in the menu.

On Android, **Default (sh)** uses `/system/bin/sh`. Automatic discovery skips that path. A profile you name for the same path remains selectable. It starts the selected shell in `files/home` under the app’s Android account. Both local and remote shells have the app’s permissions. They have no root or ADB privileges. Entering a path in another app’s private storage cannot grant access to that app’s shell. The embedded gateway must stay running to keep these shells alive.

**Terminal.** The desktop gateway starts a native PTY under a regular account. See [gateway startup](installation.md#desktop-and-per-user-gateway) for elevated services. On Windows, **Default (PowerShell)** prefers PowerShell 7 and falls back to Windows PowerShell 5.1. Unix defaults to the account’s shell. `exec` preserves terminal input, resize events, and the remote exit status. Captured output can contain both output streams and terminal escape sequences. A redirected session starts at 80 columns by 24 rows. An unprivileged gateway can host terminal and file sessions.

**Resume a shell.** Run `paxri shell home --list` to see shells started from this device, including desktop tabs. Run `paxri shell home --attach 2` to take over shell 2 with its recent output and working directory. Use the full ID from the list if two sessions have the same number. To detach in the CLI, press Enter, then type `~.` at the beginning of the line. Type `~~` to send a literal leading tilde. Running `exit` ends the shell.

Open **Sessions** to search by title, device or session number. Closing a terminal tab leaves the shell running. Choose **End session** to stop it. Rename a session to keep a custom title, or clear the name to follow the terminal title again.

After a peer disconnection, the hosting gateway keeps the shell for five minutes by default. Adjust **Settings → Terminal → Sessions → Session keep-alive** on the host. Stopping the hosting gateway ends the shell.

### Keyboard and clipboard

In a desktop terminal, right-click to copy a local selection and clear it. With no local selection, a program that captures the mouse receives the right-click and can copy its own selection. In an ordinary shell, right-click pastes. Hold Shift while dragging or right-clicking to use local selection and paste inside a mouse-aware program. The default paste shortcut is Ctrl+Shift+V on Windows and Linux, or Cmd+V on macOS. With the default bindings, Ctrl+V on Windows goes to the remote terminal.

Terminal programs can copy text to the desktop or Android clipboard using OSC 52. The client applies clipboard writes from the active terminal’s live output. Clipboard reads and clipboard writes in replayed session history are ignored.

In **Settings → Terminal**, **Features** includes **Remote clipboard writes**, which lets programs in the active terminal copy text to this device. Scroll to **Keyboard shortcuts** on desktop or tap it on Android to change the hardware shortcuts for copy, paste, zoom in, zoom out, and reset zoom. Select the current binding and press the desired keys together to save it. Esc cancels recording. The menu beside each binding can restore its platform default or disable the shortcut. **Copy** copies the local selection. With no selection, the key follows normal terminal input handling. On Android, **Choose keys on screen** in the binding menu lets you select modifiers and a key by touch. **Terminal keys** opens the on-screen key editor.

In **Settings → Interface → Terminal appearance**, change **Font size** to resize both text and cells. For example, at 20 px the default grid is 12 px wide and 24 px tall per cell. Adjust **Line height** and **Cell width** in steps of 0.05× or enter a decimal. Clear a field to restore its default.

With the terminal focused, the default zoom shortcuts are **Ctrl++** or **Ctrl+=** to zoom in, **Ctrl+-** to zoom out, and **Ctrl+0** to return to the configured size. On macOS, Command also works. Pinch with two fingers on a touchscreen to zoom the terminal. Text, column width, and line height scale together, including custom ratios. Bold text uses the same column spacing as regular text, so shell completion lists stay aligned. The remote shell receives the new row and column counts. Window titles, tabs and the rest of the interface use the system display scale. Android also respects the system text size.

**Links and bell.** Hold Ctrl (Command on macOS) and click a URL or OSC 8 hyperlink in a desktop terminal to open it. On Android, tap a link to open or copy it. You can select any part of a wrapped URL. When a program inserts its own line breaks, Paxri uses the terminal margin and URL punctuation to recognize likely continuations. Only `http`, `https` and `mailto` links open. When a program rings the terminal bell, the desktop plays the system alert sound and briefly shows a bell icon on the tab. Android plays the notification sound. Turn either feature off with **Clickable links** or **Terminal bell** in **Settings → Terminal** (`clickable_links` and `terminal_bell` in `[gui.controls]`).

Inside a terminal hosted by a gateway with shared IPC, `paxri status` queries that gateway. From the initiating computer, `paxri exec home -- paxri status` does the same. Keep the CLI beside the gateway executable. To add commands for this device, put executables in `tools/bin/` beside its `config.toml`. [Session tools and examples](installation.md#remote-terminal-tools)

### X11 and SSH agent forwarding

**Forward a display or SSH agent.** On Windows, Linux or macOS, open **Settings → Terminal → Forwarding** and enable **X11 forwarding**, **SSH agent forwarding**, or both. Both switches default to off. Open a new terminal on a supported Linux, macOS or Android peer. Both devices must allow **Port forwarding** for each other. Run `xmessage -center "Hello from paxri"` to open a window on your desktop, or `ssh-add -l` to list keys from your local agent. CLI sessions select forwarding per invocation with `-X` and `-A` (`--agent`).

```sh
paxri shell -AX home
# After detaching, find the session number and resume it with both forwards.
paxri shell home --list
paxri shell -AX home --attach 1
```

**Run an X11 program on Android.** Enable **Remote terminal** for the computer on the phone. [Set up Termux](#termux-on-android) and install the X11 applications you want to run there. On the computer, run `paxri shell -X phone --shell termux`. Replace `phone` with the phone’s name or short ID. In that shell, run an X11 application or check the connection with `xdpyinfo` if installed. The X server runs on the computer. No Termux:X11 app or manual `DISPLAY` setting is needed. This works for X11 clients only. Android app windows stay on the phone.

Update both devices together before using X11 forwarding. Paxri uses a single block format and compresses large updates when it saves space. For image viewers, a smaller window also reduces the number of pixels sent on each redraw.

The built-in Android shell supports the same forwarding options for tools available in Paxri’s sandbox. Use `paxri shell -A phone --shell termux` to use the computer’s SSH agent in Termux, or `-AX` for both services. Other programs under the same shell account can use the forwarded services while attached.

On Windows, install VcXsrv before opening an X11 terminal. With `DISPLAY` unset, paxri starts a private multiwindow VcXsrv for the attachment and closes it when the attachment ends. It compiles the keyboard layout in the background. An explicit `DISPLAY` such as `127.0.0.1:0.0` selects your running, authenticated local X server. On Unix the initiating desktop supplies `DISPLAY` and `xauth`. The X server must support untrusted authorization. The remote host can be headless. New X11 connections are authorized for 20 minutes per attachment.

Agent forwarding uses a running agent on your desktop. On Windows, paxri uses the standard OpenSSH agent pipe by default. Set `SSH_AUTH_SOCK` to a local `\\.\pipe\NAME` to select another compatible agent. On Linux and macOS, `SSH_AUTH_SOCK` selects the Unix socket. Programs running as the remote gateway user can request signatures while the attachment is active, for example when running `git fetch` with an SSH remote. The local agent applies its key constraints. Key management stays local.

Choose forwarding options when creating the shell. Detaching, losing the connection, or another viewer taking over closes the forwarded connections. When the desktop resumes a shell, it enables the features selected in Settings that the shell was created with. In the CLI, repeat the options you want to enable from the original set. A plain CLI attachment leaves the forwarding routes disabled. Restart any X11 programs whose display connection closed.

### Scripts and binary output

Use `paxri exec --pipe PEER -- PROGRAM [ARG ...]` to run a noninteractive program available to the remote shell account. It streams stdin, stdout and stderr separately, forwards stdin EOF, and returns the remote exit code. Update the CLI and its local gateway together. The CLI can send up to 32 KiB of stdin and an early EOF while the remote program starts. A failed launch can therefore consume some input. Use a binary-safe caller when capturing a file. [Example](installation.md#remote-terminal-tools)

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

In **Devices → Port forwarding**, choose **Add rule**, select a paired device, choose **TCP**, **UDP** or **TCP + UDP** under **Protocol**, and enter the listening port and target. The rule name is optional. On Android, tap the checkmark in the top bar to save. It stays dimmed until you select an available device. Bare ports use IPv4 loopback. TCP targets also try IPv6 loopback if IPv4 refuses the connection. **Forward** opens a new listening port on this computer to reach an existing service on the peer. **Reverse** opens a new listening port on the peer to reach an existing service on this computer.

```sh
paxri forward add web --peer home --listen 8080 --target 3000
paxri forward add preview --peer home --remote --listen 9000 --target 5000
paxri forward add dns --protocol both --peer home --listen 1053 --target 53
paxri forward edit web --name app --peer home --listen 8080 --target 3000
paxri forward list
```

Open `http://127.0.0.1:8080` locally to reach port 3000 on `home`. The reverse rule listens on `home` and reaches port 5000 here. The DNS rule forwards TCP and UDP on the same port. Use `--protocol udp` for UDP alone. Editing without `--protocol` preserves the existing protocol.

Choose the direction based on where the client connects, not where most of the data comes from. Both directions carry replies. For example, if a player on a phone connects to a streaming server on a PC, set up **Forward** on the phone or **Reverse** on the PC. Use only one of these. Include the server’s UDP media ports as well as its TCP control ports.

When adding a rule, fill in either **Listen** or **Target** to use the same ports on both devices. The empty field previews the matching ports on `127.0.0.1`. Type over the preview to use a different address or different ports. On the command line, omit either `--listen` or `--target`:

```sh
paxri forward add media --peer home --protocol udp --listen 47998-48000
paxri forward add sites --peer home --target server.local:8080,8443
```

The second rule listens on `127.0.0.1:8080,8443`. Only the ports are copied, never the host. Specify both sides when editing a rule, requesting an automatic listen port (`0`) or forwarding several ports to the same target port.

To map different ports, use `-` for an inclusive range and `,` to separate ports or ranges. The two sides must contain the same number of ports. Paxri pairs them in the order you enter them.

```sh
paxri forward add apps --peer home --listen 8000-8002,9000 --target 3000-3002,5000
```

This rule sends `8000` to `3000`, `8001` to `3001`, `8002` to `3002` and `9000` to `5000`. To specify a host, put it before the whole list, as in `server.local:3000-3002,5000`. You can search for `8001` in **Port forwarding** even though it is inside a range. Editing, pausing, resuming or removing the rule affects all four ports.

A rule belongs to the gateway that created it. Both devices can edit, pause, resume or remove it. To pause a rule owned by another device, run `paxri forward pause web --owner laptop`. Locally stored rules remain visible when the peer is offline. Refresh the list after a lost reply before repeating a change.

## Connection details

In **Devices**, select a peer to inspect streams, standby routes and the last minute of upload, download and latency. Choose **Reconnect** to check reachability again. Open **Network status → Nodes** to compare routes or **Logs** to filter recent events by device. See [connectivity](connectivity.md) for network settings and troubleshooting.

## Android CLI

Open **Sessions → New session → This device** on Android. The built-in shell starts in Paxri’s private home directory. [Termux](#termux-on-android) starts in its own home directory. The bundled CLI shares the app’s identity, paired devices and live connections. Use the short ID from `paxri status` in place of `abcd1234`.

```sh
paxri status
paxri shell abcd1234
paxri exec abcd1234 -- uname -a
paxri cp abcd1234:/tmp/report.txt ./
paxri forward list
```

Use `paxri shell --list` in the built-in shell for the phone’s local sessions. The phone can initiate file transfers, commands and TCP connections to peers that permit them. Use `forward --owner` to manage existing peer-owned rules. Use the app for pairing, permissions and gateway controls. Android does not start a separate gateway or host persistent CLI forwarding rules.

**Remote terminal** grants the same shell access, including use of the phone’s CLI and its paired connections. Each destination applies its permissions for the phone. Enable this only for a device you trust with that access.

## Termux on Android

Open **Settings → Terminal**. Paxri checks for the [RUN_COMMAND service](https://github.com/termux/termux-app/wiki/RUN_COMMAND-Intent) when it returns to the foreground.

- **Install** opens a guide with links to [F-Droid](https://f-droid.org/en/packages/com.termux/) and [GitHub releases](https://github.com/termux/termux-app/releases). For GitHub, choose the Android 7+ `arm64-v8a` or universal APK. Open Termux once to initialize it, then return to Paxri.
- **View versions** appears if the installed app lacks the required service. Back up your Termux files before switching installation sources. Uninstalling Termux removes its private data.

Tap **Set up** or select **Termux** as the default shell to open the **Termux** page.

**① Termux access** — Tap **Copy command**, then **Open Termux**. Paste the command and press Enter. It sets `allow-external-apps=true` in `~/.termux/termux.properties` and runs `termux-reload-settings`. This allows apps with the Termux command permission to run programs in your Termux account.

**② Android access** — Return to Paxri and tap **Allow access**. Accept the Android permission prompt. If Android stops showing the prompt, check Paxri's permissions in Android settings.

**③ Default shell** — Once both permissions show **Granted**, tap **Set as default** to use Termux for new sessions. **Selected** means Termux is already the default. This step is optional. To try Termux once, run `paxri shell --shell termux` from Paxri's built-in Android shell. Use the back arrow or swipe back to return to **Terminal**.

Paxri hides **Set up** once Android grants access. Tap the info icon beside **Sessions** to reopen the **Termux** page. **Android access** shows the system permission. After Android grants permission, Paxri checks **Termux access** at startup, when it returns to the foreground and when access is granted. This runs `true` in the background and may start the Termux service. It opens no shell session and leaves your settings unchanged. Opening the page shows the latest result without running another command. If external commands are disabled or Android blocks startup, tap **Fix access** in **Settings → Terminal**.

If **Termux access** shows **Disabled**, use **Copy command** and repeat step ①. **Unverified** means the check timed out or failed without a clear reason. Open Termux and return to the page to check again.

If you see **Start failed** or can only open sessions while Termux is running, tap **System settings** on the **Termux** page. On Xiaomi phones, allow background autostart for **Termux**. Other phones may list background restrictions under the app’s battery settings. Return to Paxri to check again. These controls are separate from the permission to run commands.

On the phone, open a trusted computer’s **Custom permissions** and enable **Remote terminal**. Run `paxri shell phone --list-shells` and `paxri shell phone --shell termux` on the computer. Replace `phone` with the paired device’s name. If Termux is the default shell, `paxri shell phone` opens it directly.

**Remote terminal** is off by default and covers every shell. Once you connect Termux, devices that already have this permission can run commands and access files in Termux, even if the old **Remote Termux sessions** switch was off. Review your global and per-device permissions before upgrading. Turning off **Remote terminal** for a device stops its running commands and ends its active and detached shells on the phone.

To run a single command from a paired computer, enable **Remote terminal** for that computer and select **Termux** as the phone’s default shell. Replace `phone` with the phone’s name or short ID.

```sh
paxri exec phone -- uname -a
paxri exec phone -c 'printf "%s\n" "$HOME"'
printf 'hello\n' | paxri exec --pipe phone -- cat
```

The first command starts a helper in Termux. Commands from the same paired device reuse the helper until it has been idle for 60 seconds. Each command runs in a separate process with its own temporary CLI endpoint. Commands can run concurrently. Revoking **Remote terminal** also stops that device’s helper.

Each command starts in the Termux home directory with the background task’s environment. Login scripts and interactive aliases do not run. Use `-c` for shell syntax. A Termux startup failure returns an error. Choose **Default (sh)** to run commands in Paxri’s private home instead. A command ends on disconnect and cannot be reattached.

In a Termux session opened by Paxri, run `paxri status` to list paired devices. Use `paxri shell home` or `paxri exec home -- uname -a` with your computer’s name. Local file paths for `paxri cp` belong to Termux. Use the Paxri app or its built-in shell to manage the phone’s own sessions.

Paxri adds the bundled CLI to this session’s `PATH`. It leaves your Termux startup files and separately opened Termux shells unchanged. No package or SSH server is needed. Detaching keeps the connection alive. Reattach from the device that started the session. Use `exit` or **End session** to close the connection and remove the temporary CLI link and socket. Stopping either app can end the session.

While a session is active, other programs running under the same Termux account can access its temporary socket. Only run trusted programs in that account. The phone’s private gateway socket and device key stay inside Paxri.

## Android controls

Tap the terminal to open the keyboard. Drag to scroll or pinch to zoom. Hold a modifier or tap it to latch it for the next key. Press Back to return to the session list.

The terminal toolbar stays below the terminal as you move or resize a floating window. If the keys do not fit when the keyboard opens, scroll the toolbar vertically. The toolbar slides down when you leave the terminal. Preview and customize the same keys in **Settings → Terminal → Terminal keys**.

Use **Settings → Gateway → Background service** to keep the embedded gateway running after leaving the app. **Screen-off keep-alive** holds CPU and Wi-Fi locks while running. See [Android configuration](configuration.md#android) for storage and keyboard settings.

If Android closes the window while the gateway stays running, reopening Paxri returns to the active terminal. Paxri waits for the device to reconnect if needed. It can only reattach while the remote host still has that session. It never creates a replacement shell automatically. Leaving the terminal with **Back** clears this shortcut. After a gateway or app process restart, use **Sessions** to resume shells still running on another device.

## Updates

Open **Settings → About Paxri**. Select the circular arrow beside the installed version to check for updates. When an update is available, select the down arrow to download it. A progress ring replaces the arrow and the percentage appears below the version. Paxri waits after verifying the download, even when **Download updates automatically** is on.

When you are ready, select the circled up arrow beside **Restart to update** on desktop or **Install** on Android. The desktop restarts after installation. Android opens the system installer.

Android runs automatic checks and downloads silently. The shortcut beside your device name at the bottom of the Android navigation drawer or desktop **Devices** sidebar shows the same download arrow, progress ring and circled up arrow as **Settings → About Paxri**.

On desktop, Paxri asks before interrupting active terminal tabs or gateway activity, even if no tabs are open. **Stop and update** closes the tabs, ends all sessions hosted on this computer and interrupts file transfers and forwarded connections. This includes detached sessions and work started from another device. Save your work before confirming.

On Android, select **Close tabs and update** to continue with active terminal tabs. On either platform, **Cancel** keeps your work and the verified download. If installation fails, you can retry with the same package while the app stays open. If the package is missing or damaged, choose **Download** again. See [Upgrading](installation.md#upgrading) for permissions and manual installation.

**Update channel** defaults to **Stable**. Choose **Dev** for development builds from `main`. Each channel checks only its own signed update list. Changing channels discards a pending download. Switching back waits for a newer stable version. Automatic checks run shortly after startup and daily while the app stays open.

On **Dev**, the build time appears beside the installed version, for example `2026-12-19 06:30:00 UTC`. Paxri offers an update only if the published build is later and the app version is not lower. A different commit with the same or an earlier timestamp does not trigger an update. If you built Paxri from source without a timestamp, only a higher app version qualifies.

## Reset app settings

In the separate **Reset app settings** card under **Settings → About Paxri**, choose **Reset…**. Confirm with **Reset settings** to restore the default theme, tab position, terminal display, zoom, shortcuts and controls. This also resets the Android keyboard toolbar. Remote clipboard access and clickable links are enabled by default.

Your device name, keys, pairings, forwarding rules, gateway and network settings stay unchanged.
