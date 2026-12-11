# paxri

paxri (Peer Access eXchange & Remote Interconnect) lets you open shells, copy files, and forward TCP and UDP ports between paired computers across networks. Its Rust CLI and GPUI desktop app use the same background gateway and TOML configuration.

The gateway establishes an authenticated iroh connection to each peer. Terminal sessions, file transfers, and forwards each open their own stream on that connection. Peers race direct IPv4 and IPv6 with available relay routes. A relay can take over from a working direct path when both gateways measure the same relay service and the complete route is at least 5 ms faster. A healthy route changes after three consecutive qualifying measurements. A failed route immediately gives way to an available path. A TURN service can assign different relay IPs to the two devices. **Settings → Network → Allow TURN relay** lets each gateway obtain a temporary login from its node directory when a connection needs TURN. If QUIC loses the TURN path, the gateway can validate it again while streams continue over the native relay. Enable **Allow proxy and VPN bypass** to compare the system route with reachable Wi-Fi, Ethernet and cellular paths. A faster proxy or VPN can stay selected. Enable **Allow multiple network interfaces** (`network.allow_multi_interface`) to let the gateway open a second **Auxiliary data connection** across an identified secondary network interface (such as Ethernet + Wi-Fi on desktop or on-demand cellular alongside Wi-Fi on Android) when real application traffic keeps the primary path busy. Setup validates connectivity within a bounded deadline. The gateway observes actual data streams to decide when additional streams can use that connection; it does not run a bandwidth test. Terminals and control traffic keep using the primary connection. All three settings are available on desktop and Android. [TURN and network settings](docs/connectivity.md#turn-candidates)

**Settings → Network** has searchable multi-select fields for **Node directories**, **Relay nodes** and **TURN servers** on desktop and Android. Automatic relay selection includes iroh’s four official nodes plus current directory entries. TURN entries show the host and port first, with **UDP**, **TCP** or **TLS** on the right. Focus a field to see its suggestions. Type to filter, select an entry to toggle it, or type a full server URL and press Enter to add it. Submitting an already selected URL keeps it selected. Changes save immediately under `[network]` in `config.toml`. **Reset** restores automatic selection for that field. The gateway refreshes expiring directories in the background. [Network settings](docs/connectivity.md#node-directories)

**Devices** shows paired peers with their current route and end-to-end **Peer RTT**. Open a device to see each active connection’s streams, live upload, download and latency charts, copyable addresses, validated standby routes ordered by **Peer RTT**, recent route selections and **View connection logs**. A fast direct connection can keep TURN ready when both gateways’ measurements predict a faster backup than the available native relay. TURN shows the local host, port and transport. Its remote allocation appears in the connection details. Open **Network status** from the desktop Devices sidebar or Android navigation drawer for **Nodes** and **Logs**. **Nodes** lists route nodes and directory sources. Search for an address, transport, device or status. Filter by node type, usage or paired device. Choosing a device shows its current and standby paths. Active direct paths appear first with their **Peer RTT**. TURN and native relays show local **Node RTT**. The remaining entries are ordered by their displayed latency. Expand a row for route details or a directory’s full URL. **Logs** shows up to 4,096 recent network events, newest first. The gateway restores them from the profile’s JSON Lines file (normally `log.jsonl`) after a restart and sends diagnostics to the platform log. When reading older entries, select the floating up arrow to return to the latest event. Search the log or open the filter button to choose a device or a minimum log level. The underline matches the width of the selected label. On Android it follows your finger as you swipe between the tabs. You can grab a moving tab to reverse direction. Drag right past **Nodes** to pull out the navigation drawer. A leftward drag stops at **Logs**. An inward swipe from either system back edge returns to the previous page. The menu button opens the navigation drawer.

## Get started

Download the archive for your OS from the **paxri rolling build** prerelease. Each successful `main` build updates the same page. Builds are available for Windows x64, Linux AMD64 and ARM64, and macOS Intel and Apple Silicon. Extract the archive and keep the three programs together. The CLI is `bin/paxri` on Unix and `paxri.exe` on Windows. This README and `installation.md` sit at the top of each archive. Third-party licenses are in `licenses/`, or `paxri.app/Contents/Resources/licenses/` on macOS. [Download the rolling build](../../releases/tag/rolling)

For a headless Linux node, run these commands in the directory containing [compose.yaml](compose.yaml).

```sh
docker compose up -d --wait
docker compose exec gateway paxri pair code
```

Compose pulls `ghcr.io/99percentpeople/paxri:dev`. You can also pin an image by commit or load it offline. [Installation](docs/installation.md)

Linux archives come in glibc builds for AMD64 and ARM64 and a musl build for ARM64. All three include the CLI, gateway, and GUI. On an ARM64 router you can extract just the CLI and gateway from the musl archive. [Headless installation](docs/installation.md#headless-arm64-musl-installation)

Linux and macOS resident gateways support a shared Unix socket (default) or named FIFOs. Choose **Settings → Gateway → Resident IPC transport**, or run `paxri gateway ipc-transport fifo` and then `paxri gateway restart`. The CLI and desktop discover the selected transport at the same IPC address. [Gateway setup](docs/installation.md#resident-ipc-transport)

A pre-paired host can run just `paxri-gateway --no-ipc --config config.toml --key device.key`. It serves configured peers and forwarding rules without opening a local management socket. [Standalone gateway](docs/installation.md#standalone-gateway)

## Pair two computers

Open **paxri** on macOS or run `paxri-gui` on either desktop. In **Devices**, choose **Add Device** at the end of the device list to see the local pairing code or enter one from another device. Enter the first computer’s code on the second, then approve the request on the first. Share the code with the person who controls the other device. Approval grants shell and file access as the gateway account. Paired devices can forward traffic to TCP and UDP addresses reachable by the gateway and bind listening ports with the gateway account’s privileges.

The CLI performs the same steps. On **both** computers, start the gateway if it is idle:

```sh
paxri gateway start
```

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

For a small terminal, save the QR image with `paxri pair qr --svg > pairing.svg` and open it in a browser. Each code is valid for 60 seconds. In the desktop pairing dialog, the circle at the right of the device header empties as the code expires and refills when the QR code changes. For a fresh terminal QR or text invitation, run `paxri pair qr` or `paxri pair code` again. Restarting the same profile with the same device key restores the code and its original expiry. A request received in time can still be approved after the code changes. Use `paxri pair refresh` to replace the code immediately and dismiss pending approvals.

Run `paxri --oneshot pair listen` to issue an invitation from a terminal without a resident gateway. If the gateway needs a new code while the network is starting, it waits up to 20 seconds for an address. On a slow HTTP proxy, the gateway can connect to an automatic relay even when latency checks time out. Copy the printed code to the other device. The listener shows the requesting device’s name and public ID. Enter `yes` to approve it. By default the command exits after the first approval. `--max-devices 3` waits for three distinct approvals, `--timeout 90` limits the wait to 90 seconds, and Ctrl+C stops listening. `--auto-accept` grants access to devices that present the current invitation without prompting. New codes print on stdout as they rotate. Prompts and results go to stderr.

`paxri pair accept` and `paxri pair decline` accept a full public ID or a unique hexadecimal prefix of at least four characters. Peer commands accept the displayed device name, the full public ID, or a unique hexadecimal prefix of at least four characters.

Desktop and Android wait up to two minutes for approval. Canceling or reaching the deadline withdraws that request, including an approval the other device has just saved. On Android, tapping **Cancel** removes the request from the device list immediately. You can pair again with a fresh request.

To unpair in the desktop app, open **Devices**, select the device, and choose **Unpair device**. Desktop and Android revoke access and remove the device from the list as soon as the local change is saved, even if the other device is offline. Unpairing also removes local aliases and forwarding rules for that identity. Pairing again requires a new approval.

The gateway tries to notify the other device in the background for up to two minutes. You can inspect these notifications in the `pairing.pending_unpairs` field of `paxri status --json`. Restarting the gateway preserves the original deadline. At expiry the gateway deletes the notification. A device that stayed offline may still list this device, but its old pairing cannot grant it access here. A restored local pairing takes precedence over an old outgoing notice.

## Use a paired device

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

**Terminal.** The gateway starts a native PTY under its own account. Windows prefers PowerShell 7 and falls back to Windows PowerShell 5.1. On Unix it uses the account’s shell. `exec` preserves terminal input, resize events, and the remote exit status. Captured output can contain both output streams and terminal escape sequences. A redirected session starts at 80 columns by 24 rows. An unprivileged gateway can host terminal and file sessions.

**Resume a shell.** Run `paxri shell home --list` to see shells started from this device, including desktop tabs. Run `paxri shell home --attach 2` to take over shell 2 with its recent output and working directory. Use the full ID from the list if two sessions have the same number. To detach in the CLI, press Enter, then type `~.` at the beginning of the line. Type `~~` to send a literal leading tilde. Running `exit` ends the shell.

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

On Windows, switching from Chinese composition to English input commits the pending letters as normal text. On Linux, ending composition clears any leftover preview. When the input method cancels composition, it does not insert the preview.

In **Settings → Terminal controls**, **Features** includes **Remote clipboard writes**, which lets programs in the active terminal copy text to this device. Scroll to **Keyboard shortcuts** on desktop or tap it on Android to change the hardware shortcuts for copy, paste, zoom in, zoom out, and reset zoom. Select the current binding and press the desired keys together to save it. Esc cancels recording. The menu beside each binding can restore its platform default or disable the shortcut. **Copy** copies the local selection. With no selection, the key follows normal terminal input handling. On Android, **Choose keys on screen** in the binding menu lets you select modifiers and a key by touch. **Terminal keys** opens the on-screen key editor.

With the terminal focused, the default zoom shortcuts are **Ctrl++** or **Ctrl+=** to zoom in, **Ctrl+-** to zoom out, and **Ctrl+0** to return to the configured size. On macOS, Command also works. Pinch with two fingers on a touchscreen to zoom the terminal. Text, column width, and line height scale together, including custom line heights. Bold text uses the same column spacing as regular text, so shell completion lists stay aligned. The remote shell receives the new row and column counts. Window titles, tabs and the rest of the interface use the system display scale. Android also respects the system text size.

**Links and bell.** Hold Ctrl (Command on macOS) and click a URL or OSC 8 hyperlink in a desktop terminal to open it. On Android, tap a link to open or copy it. Only `http`, `https` and `mailto` links open. When a program rings the terminal bell, the desktop plays the system alert sound and briefly shows a bell icon on the tab. Android plays the notification sound. Turn either feature off with **Clickable links** or **Terminal bell** in **Settings → Terminal controls** (`clickable_links` and `terminal_bell` in `[gui.controls]`).

Inside a terminal hosted by a gateway with shared IPC, `paxri status` queries that gateway. From the initiating computer, `paxri exec home -- paxri status` does the same. Keep the CLI beside the gateway executable. To add commands for this device, put executables in `tools/bin/` beside its `config.toml`. [Session tools and examples](docs/installation.md#remote-terminal-tools)

Use `paxri exec --pipe PEER -- PROGRAM [ARG ...]` to run a noninteractive program available to the remote gateway account. It streams stdin, stdout and stderr separately, forwards stdin EOF, and returns the remote exit code. Both gateways must support this mode. With a screenshot tool installed on the peer, an application can read its PNG directly from stdout. Use a binary-safe caller such as Python’s `subprocess.run(..., capture_output=True)`.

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

**Temporary gateway.** Choose **Settings → Gateway → Startup behavior → While the app is open** to run a private gateway over named pipes. Devices, pairing, terminals and forwarding stay available until the last desktop window closes. The CLI can run its own gateway for a single command with `--oneshot`. Each device key has one owner at a time. Choose a resident startup mode to share a gateway between the GUI and CLI. To pair a new profile and reuse it from a script, run these commands on the computer receiving the code.

```sh
paxri --oneshot --profile ./travel/config.toml pair join "PAIRING_CODE"
paxri --oneshot --profile ./travel/config.toml exec --pipe home -- uname -s
paxri --oneshot --profile ./travel/config.toml connect home 22
```

The issuer runs `paxri pair code` and approves the request with `paxri pair accept DEVICE_ID` or in the app. The joining CLI creates the profile and its sibling `device.key` on first use. Approval prints the saved peer alias (here, `home`). Press Ctrl+C while waiting to withdraw the request. A running gateway has exclusive use of that key. Omit `--oneshot` to use a running resident gateway.

**Files.** `paxri cp` transfers in either direction. `peer:path` is relative to the gateway user’s home directory unless the path is absolute. Use `-r` for directories, `-p` for timestamps and supported Unix permission bits, `-n` to skip existing files, `-v` for per-file reporting, and `-q` for errors only. Multiple sources require an existing destination directory. An interrupted file keeps its previous contents. Completed files in the same transfer remain on disk. When **Settings → Network → Allow multiple network interfaces** is enabled on both devices and an identified secondary physical interface is available, sustained primary-path load can open an **Auxiliary data connection** in the background. New file, port-forwarding, and `exec --pipe` streams can use it while the relevant primary direction remains under pressure and the auxiliary path has room for more traffic. Admission follows actual application traffic and QUIC congestion signals. Existing streams keep their original connection; once primary pressure subsides, new streams use the primary again. High-priority terminals and control probes always stay on the primary. Run `paxri status PEER` to see the active paths.

**Port forwarding.** In **Devices → Port forwarding**, choose **Add rule**, select a paired device, choose **TCP**, **UDP** or **TCP + UDP** under **Protocol**, and enter the listening port and target. The rule name is optional. Bare ports use IPv4 loopback. TCP targets also try IPv6 loopback if IPv4 refuses the connection. **Forward** opens a new listening port on this computer to reach an existing service on the peer. **Reverse** opens a new listening port on the peer to reach an existing service on this computer.

```sh
paxri forward add web --peer home --listen 8080 --target 3000
paxri forward add preview --peer home --remote --listen 9000 --target 5000
paxri forward add dns --protocol both --peer home --listen 1053 --target 53
paxri forward edit web --name app --peer home --listen 8080 --target 3000
paxri forward list
```

Open `http://127.0.0.1:8080` on this computer to reach port 3000 on `home`. If `home` serves DNS on TCP and UDP port 53, `dig @127.0.0.1 -p 1053 example.com` and `dig +tcp @127.0.0.1 -p 1053 example.com` use the same rule. Choose `--protocol udp` for UDP alone. TCP is the default for new rules. On edit, omitting `--protocol` preserves the rule's current protocol. Wide tables show the selected mode in the **Protocol** column. In compact lists, the protocol and route appear together below the rule name. **TCP + UDP** listens on the same port for both protocols. Enter `0` to let the gateway choose a shared port. Both devices can edit, rename, pause, resume or remove their shared rule. The creating gateway stores it. From the other device, use the owner in the list, for example `paxri forward pause web --owner laptop`. Moving a paused rule to another device saves it there without opening the port. You can resume it on the new owner. Locally stored rules remain visible when the peer goes offline. Rules stored on the peer appear while it is connected. To open a TCP stream directly on stdin/stdout, use `paxri connect home 3000`. [Example configuration](examples/laptop.toml)

**Desktop.** Select a peer in **Devices** to see its connection, or open its actions menu and choose **Reconnect** to re-check availability and renegotiate a faster direct or relay path. Open **Sessions** in the sidebar to find terminals across paired devices, or open it from a device’s details to filter by that device. Search by terminal title, device, or session number and filter by state. The header shows how many sessions match out of the total. **Port forwarding** lists rules for all devices. Filter by device, add a rule, or open a row’s menu to edit, pause, resume, or remove it. Use the floating terminal button in the lower-right corner to open another session. With multiple available peers, it opens a device picker. The **+** button after the tabs groups sessions by device. Choose **New** beside a device to start a shell, or choose a detached session to reopen it in a tab. Press Ctrl+F (Command+F on macOS) to jump to the search field in Devices, Sessions, Port forwarding or Settings. Esc clears it. Tabs can be renamed, reordered, and detached. When the top tabs no longer fit, use the arrows at either end of the strip to scroll without switching tabs. When you close or detach the active tab, or its shell exits, the window returns to the last tab you visited that is still open there. Closing a background tab keeps the current tab active. Dragging a top tab across **End session**, **Sessions**, or **Settings** keeps the current page visible. Closing a tab or the last GUI window leaves its shell running on the peer gateway and preserves its title. Open **Sessions** to resume it, or choose **End session** from its row menu to stop it. The gateway also ends a session when the shell exits or when the initiating device stays disconnected longer than the hosting gateway’s **Session keep-alive**. Set it in **Settings → Gateway** to 5 minutes (the default), 30 minutes, 1 hour, 6 hours, 24 hours or Forever. It is saved as `session_keep_alive` in `[gateway]`, and changes apply to running sessions. Settings includes application appearance, terminal colors, cursor, and gateway startup.

Device details show each active connection below **Sessions** and **Port forwarding**, including its streams, route details, standby paths, recent route selections, **View connection logs**, and the last minute of upload, download and end-to-end latency. The charts update about once per second while an online device's details are open. They keep their history when the connection switches between direct, TURN and relay paths or changes relay nodes. A new connection starts its own history. Upload and download use a zero baseline. The latency chart fits the recent round-trip times and leaves room around small fluctuations. Offline devices show their current state and **View device logs**. Selecting a log button opens **Network status → Logs** filtered for that connection or device. On Android, press Back to return to that device.

On desktop and Android, **Sessions** follows each terminal through **Starting**, **Attaching**, **Open**, **Reconnecting**, **Stopping** and **Ended**. **Open** means the terminal stream is ready. During a reconnect, selecting the row brings you back to the same terminal. **Detached** means the peer gateway has a shell you can resume. If an attachment fails, including when the gateway has lost the shell, the row stays **Ended**. Open it to read the reason and the last terminal output. Close the view to resume a shell the gateway still hosts.

The first launch of `paxri-gui` opens **Devices**. Opening it again on the same desktop brings the last active window forward with its current tab, including when the window is minimized. An open modal dialog receives focus with its workspace. On Wayland, a launch without an activation token can leave focus in the current application. From a terminal, `paxri-gui` accepts the same commands as `paxri` and runs them through the CLI beside it. The CLI runs standalone network probes through the gateway executable in the same directory.

Tap or click a settings switch to toggle it, or drag its thumb horizontally and release to select a side. The thumb and track color follow the drag directly and settle in 100 ms after a click or release.

Menus and selection lists ease into place over 180 ms and fade out over 140 ms. Reopening a closing menu reverses the animation from its current position. Filtered server suggestions stay in place as the list closes. Menus scale from 95% to full size. Selection lists scale only in height to keep the selected row aligned with the field. Android dialogs, the backdrop behind desktop modal windows, and in-app notifications use the same fade.

Tab arrows, mouse wheel steps in tabs and lists, and clicks on a list’s scrollbar track scroll smoothly. Repeated input extends the scroll. Pixel-based touchpad input and scrollbar dragging follow your movement directly. The desktop app reads the system’s reduced-motion preference at startup on Windows, macOS, and desktops that use GNOME’s animation setting. Enabling this preference makes menus, modal backdrops, and notifications appear and disappear immediately.

Desktop and Android give each remote **Sessions** and **Port forwarding** list refresh up to eight seconds, including one retry if the connection stalls. If a remote forwarding change loses its reply, refresh **Port forwarding** to see which rules the peer applied before trying the change again.

## Android client

Drag a list with a finger or the left mouse button to pan it. Release to coast, or drag the visible thin scrollbar to move directly through a list or terminal history. After scrolling stops, the scrollbar fades slowly at first and then clears. An external mouse wheel scrolls lists, menus and the navigation drawer smoothly. In a terminal, the wheel scrolls history or sends mouse input to the running program.

The ARM64 Android client uses GPUI for the device list and terminal, the Android input method for typing, and the desktop gateway's pairing and PTY protocols. It requires Android 10 or later and a Vulkan-capable GPU.

When you reopen a hosted session, the Android client restores terminal history in the background and then displays live output. Settings and terminal pages upload new glyphs in batches to shorten pauses on first open.

Swipe right on a settings detail page to preview the previous page. The page moves a short distance until you release the gesture. A thin divider follows the page edge when you open the navigation drawer or slide between pages. The terminal shortcut bar slides up when you enter a session and starts sliding down as soon as you begin to leave. The floating action button shrinks to 95% and fades out as soon as you leave. The next page’s button grows and fades in once the page transition finishes. Cancelling a back gesture reverses these animations from their current position and keeps the current field and keyboard open. In-app dialogs fade, scale between 95% and full size, and slide a short distance as they open and close. Dialogs and in-app messages stay above the on-screen keyboard.

On the **Devices** home screen, search the device list or filter by operating system. Open **Sessions** from the navigation menu for the same session search, filters, and floating terminal button as on desktop. Use the session row menu to end or rename a session. **Rename session** is also available in the terminal menu. A manual name stays with that session across app restarts. Clear the name to follow the terminal title again.

Android runs an embedded background gateway decoupled from the UI activity and hosted by a silent connected-device foreground service (`ConnectionService`), mirroring the desktop gateway model. Open **Settings → Gateway** to inspect status, diagnostics and the **Device ID**, **Start** / **Stop** / **Restart** the gateway, toggle **Background service** (`gateway.background_service`, keeps the gateway alive across app switches, activity recreations, and dismissing the app from Recents), toggle **Screen-off keep-alive** (`gateway.screen_off_keep_alive`, holds CPU and low-latency Wi-Fi locks while running), or open **Battery optimization** to allow unrestricted background activity. With **Background service** off, closing the activity stops the embedded gateway. Pressing Home only hides the activity. The service monitors system network changes in the background without prompting for notification permissions on Android 13+.

Download `paxri-android-arm64.apk` from the rolling prerelease. Rolling builds use a fixed signing key so you can install updates over an existing fixed-signature build and keep your pairings and settings. Moving from an earlier development-signed APK requires a one-time uninstall, which clears its app data. Pull requests still produce a development-signed APK. [Rolling prerelease](../../releases/tag/rolling) · [Build runs](../../actions/workflows/builds.yml)

To build the development APK, install JDK 17, Python 3, Android SDK Platform 35, Build Tools 35.0.0 and the NDK (tested with r26b). Set `ANDROID_HOME` to the SDK directory and `ANDROID_NDK_HOME` to the NDK directory. From the repository root run:

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk --locked
python3 mobile/android/build.py
adb install -r dist/android/paxri-android-arm64.apk
```

On ARM64 Linux, the SDK tools must also run on the build host. If you already have an NDK cross toolchain, set `CC_aarch64_linux_android`, `CXX_aarch64_linux_android`, and `CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER` to its compiler drivers. With an explicit linker the packaging script invokes Cargo directly.

On the computer, open **Devices** and choose **Pair a device** (the floating **+** for your first pairing), or run `paxri pair qr`. In the Android device list, tap the floating **+** button at the bottom right to open the pairing dropdown above it. The **+** rotates into **×**. Tap it again to close the menu. Choose **Scan QR code**, allow camera access, and point the camera at the code. To scan a saved screenshot, tap **Choose QR image**. Choose **Enter pairing code** to paste a text invitation from `paxri pair code`. Approve the phone’s request on the computer to complete pairing.

The device list shows connection state and the last observed change. Open a connected computer to see its direct or relay path, upload and download rates, and round-trip latency, or choose **Reconnect** from its top-bar menu to re-check reachability and renegotiate a faster path. Tap the floating terminal button at the bottom right to start a session, then tap the terminal to open the keyboard. Drag one finger to scroll or pinch with two fingers to zoom. The phone remembers the zoom level. The back arrow returns to the device’s session list and keeps the shell running. Reopen a session to continue, start another shell, or choose **End session** in the top bar to release it. Sessions last while the Android app process is running. On the Android terminal toolbar, hold an arrow key, Backspace, Delete, Page Up, Page Down, or Space to repeat it at the system keyboard rate. Release it or slide off the key to stop. Hold Ctrl, Alt or Shift while pressing another key, or tap a modifier to latch it for the next key. Tap a latched modifier again to cancel. Modifiers can be combined with each other, the software keyboard, and the terminal toolbar. The PTY resizes when the keyboard opens or closes. The app keeps the screen awake while it is in the foreground.

Android uses the same `config.toml` format as desktop. Its private `files/config.toml` holds the device name, pairing grants, forwarding rules, network settings and interface preferences. Both clients save learned addresses, device history and pending unpair notifications in a SQLite database named `state.db` alongside the configuration. Reading status or rotating a pairing code leaves the configuration file untouched. On upgrade Android adopts the existing `files/node.toml` and its state. On first install it creates `files/config.toml` with the default settings. Devices paired only in the old `peers.json` must be paired again. The identity key stays in `files/device.key`.

In **Settings → Terminal keys**, edit each row as a comma-separated list. The preview updates as you type. Add or remove individual keys in the text field. Use **Add row** for a new row or tap the trash icon beside a row to delete it. Use `Comma` for a literal comma. Key vibration, height steps and row removal apply immediately to open sessions. Text fields save when you finish editing or leave the page. **Restore defaults** restores the two default rows at 40 dp, with ↑ above ↓ and PgUp above PgDn. The `gui.keybar.rows` array contains one inner array per row.

```toml
[gui.keybar]
row_height = 40
haptics = "standard"
rows = [
  ["Esc", "Tab", "Ctrl", "Alt", "Home", "Up", "End", "PageUp"],
  ["Keys", "Shift", "Backspace", "Enter", "Left", "Down", "Right", "PageDown"],
]
```

On desktop and Android, open **Settings → Network → Relay nodes**. Focus the field to see built-in and discovered nodes with their connection state and probe latency. Type a region, hostname or URL to filter the list. Click a row to select or deselect it. For a new HTTP(S) URL, press Enter or choose the **Add** row. Selected nodes appear as removable tags. To apply a changed relay selection, open **Settings → Gateway** and choose **Restart**. [Relay configuration](docs/connectivity.md#public-relay-and-udp-discovery)

The terminal header shows the active path. Public relays use Android's certificate verifier. The APK includes the verifier's network security resource so Android can retrieve signed revocation lists from the certificate authorities listed by the verifier.

## Build and develop

CI builds use Rust 1.98.1. The default workspace build produces the headless CLI and gateway. The desktop and Android apps are separate packages that share one pinned GPUI core.

```sh
python3 compat/prepare.py
cargo build --locked
cargo build --locked -p paxri-gui
target/debug/paxri --help
target/debug/paxri config check examples/home.toml
```

After checkout or a dependency patch update, run the preparation command with Python 3 and Git. Release and Android build scripts run it automatically. [Dependency patches](docs/builds.md#dependency-patches)

Linux desktop builds require development libraries for Fontconfig, FreeType, XKB (including X11), Wayland, X11 and Vulkan. A graphical session and a working Vulkan driver are required to open the GUI. For the Windows desktop use MSVC Build Tools and the Windows SDK. macOS desktop builds use Xcode and its Metal tools. The CI workflow lists the Linux packages.

Run the checks that cover the change, for example `cargo test --locked -p paxri-files` or `python3 scripts/check-gateway.py --file-copy` after building the headless binaries. On Linux, `python3 scripts/check-bulk-paths.py passive` keeps a real primary transfer running while checking auxiliary routing for files, port forwards and `exec --pipe`, terminal continuity, return to primary after load subsides, and idle retirement in isolated network namespaces. The `download`, `slower`, `asymmetric`, `simultaneous`, `revoke`, `disabled`, and `shared` modes cover direction, link rate, arbitration, revocation, and single-interface cases without preclassifying auxiliary bandwidth. It uses `ip`, `tc`, `ethtool` and `unshare`. To keep a Windows checkout in sync from Linux, use `python3 scripts/sync-windows.py --host WINDOWS_SSH_HOST --watch --dev`. [Development and architecture](docs/architecture.md)

On Linux, `python3 scripts/check-gateway.py --terminal-forwarding` tests CLI reattachment, X11 windows and SSH agent signing between two temporary gateways. It uses the debug CLI and gateway, Xvfb, xauth, xdpyinfo, xmessage, xwininfo, xdotool and the OpenSSH client tools.

## Documentation

- [Installation and downloads](docs/installation.md)
- [Architecture and desktop development](docs/architecture.md)
- [NAT traversal, IPv6, relays, and reproducible network tests](docs/connectivity.md)
- [Configuration and native wire protocol](docs/native-protocol.md)
- [Build and distribute paxri](docs/builds.md)
- [Contributor and coding-agent guide](AGENTS.md)
