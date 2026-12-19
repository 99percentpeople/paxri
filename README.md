# <img src="assets/paxri.svg" width="36" height="36" align="texttop" alt=""> Paxri

Open a shell, copy files and forward TCP or UDP ports between paired devices. Connect directly across networks or use a relay when a direct path is unavailable.

[Download the latest release](../../releases/latest) · [Installation](docs/installation.md) · [User guide](docs/usage.md) · [Release notes](CHANGELOG.md)

![Paxri showing two paired Linux devices and five active port forwarding rules](assets/desktop.png)

## Get started

Download the archive for Windows x64, macOS (Apple silicon or Intel) or Linux (AMD64 or ARM64). Extract the whole archive and keep the three programs together. Android uses a separate ARM64 APK. On Android 12 and later, the startup logo and background follow **Settings → Interface → Theme**. Choose **System** to follow the phone's theme.

1. Open `paxri-gui.exe` on Windows, `paxri.app` on macOS or `bin/paxri-gui` on Linux.
2. In **Devices**, choose **Pair a device**. Enter the code on the other computer, or tap **+** on Android and choose **Scan QR code**.
3. Check the requesting device on the first computer and approve it. Select the connected device to start a terminal.

**Only approve devices you trust.** By default a paired device can run commands, access files, open listening ports and reach services available to the gateway. Set tighter defaults before pairing in **Settings → Permissions**.

## Pair from the command line

Put the extracted binaries on your `PATH`. On the computer you want to reach, run the following commands and leave the prompt open.

```sh
paxri gateway start
paxri pair listen
```

On the second computer, paste the invitation printed by the first.

```sh
paxri gateway start
paxri pair join "PAIRING_CODE"
```

Approve the request on the first computer. Run `paxri status` on the second to find the device name or short ID. Quote names with spaces, as in `paxri status "My phone"`. The examples below use `home`.

## Use a paired device

```sh
paxri shell home
paxri exec home -c 'uname -s && uptime'
paxri cp build.zip home:Downloads/
paxri forward add web --peer home --listen 8080 --target 3000
```

Open `http://127.0.0.1:8080` to reach the service on port 3000 at home.

- **Terminals** · Open **Sessions → New session** and choose **This device** for a local shell on desktop or Android. The shell opens directly when there is only one target. Run `paxri shell` for a local shell in the CLI. Reattach to a running shell from **Sessions**. If Android recreates the window while the gateway stays running, Paxri returns to the terminal you were viewing. Customize the Android shortcut bar in **Settings → Terminal → Terminal keys**. The phone’s volume keys still control system audio while a terminal is open. Open wrapped terminal links from any line. Use `exec --pipe` for scripts and binary output.
- **Files** · Copy files and directories in either direction with the CLI.
- **Port forwarding** · Create local or reverse rules for TCP, UDP or both. Forward [a range or list of ports](docs/usage.md#port-forwarding) in one rule, such as `8000-8002,9000` to `3000-3002,5000`. When adding a rule, leave either side blank to use the same ports on `127.0.0.1`.
- **Connections** · Open a device to see live traffic and latency on desktop and Android. Expand **Route details** for addresses and route changes. Route details, network nodes and **Gateway details** expand in place. Select the same control again to reverse the animation.

The CLI and desktop app share a local gateway. Android bundles the same `paxri` CLI. In a [phone terminal](docs/usage.md#android-cli), run `paxri status` to see the devices paired with the embedded gateway. For a headless computer, see [Docker](docs/installation.md#docker-on-linux) or [Linux system service](docs/installation.md#linux-system-service).

## App settings

Desktop dialogs limit their width and adjust their height as text wraps. On small displays, the body scrolls while the title and action buttons stay visible.

On desktop, **Settings → This device → App privileges** shows whether the app is running as an administrator. The gateway can run under a different account.

Use **Settings → Permissions** to control **Command execution** (including shells and file transfers) and **Port forwarding**. Open a device in **Devices** to find the same settings under **Custom permissions**. The switches show the current global values and are read-only until you turn on **Custom permissions**. Turn it off to follow global settings again. On Android, **Remote terminal** is off by default. Enable it for a trusted device to let it open shells and run commands with access to Paxri’s private files and CLI connections to other paired devices. [Examples](docs/usage.md#device-permissions)

Paxri stores device identities in the system credential store when available. In that case, `device.key` holds only a reference and the public device ID. Read [Device key storage](docs/installation.md#device-key-storage) before moving a profile or enabling startup before sign-in.

Choose **Settings → Gateway → Startup behavior → At system startup** to start the gateway before sign-in. Approve the system prompt if asked. [Startup options](docs/installation.md#desktop-and-per-user-gateway)

Use `paxri shell --list-shells` locally or `paxri shell home --list-shells` on a paired device. Start one session with `paxri shell home --shell bash`, a saved profile name or an absolute path on that device. The override leaves the host preference unchanged and survives detaching and reattaching.

Choose **Default shell** in **Settings → Terminal → Sessions** on the device that hosts the shell. On Android, **Default (sh)** represents `/system/bin/sh`. Open the menu to refresh detected shells or choose **Custom path…** to enter an executable’s absolute path. If **Shell profiles** shows **No shell profiles yet**, select **+** beside the heading to save your first shell path. Use the pencil beside a profile to edit it. Both actions open a desktop dialog or an Android editor page. On Android, check the path status below the settings card and tap the checkmark in the top bar to save. The choice applies to new local and paired sessions. Existing sessions keep running. **Session keep-alive** controls how long the host keeps a shell after a paired device disconnects.

On Android, [connect Termux](docs/usage.md#termux-on-android) to use its login shell inside Paxri. The **Termux** page in **Settings → Terminal** offers installation links and guides you through **① Termux access**, **② Android access** and **③ Default shell**. After Android grants access, Paxri checks Termux at startup and when the app resumes. Tap the info icon beside **Sessions** to see the latest result or **Fix access** if a check fails. Select **Termux** as the default or run `paxri shell phone --shell termux` for one session. In a Termux session opened by Paxri, run `paxri status` or `paxri shell home` directly. The bundled CLI disconnects when the session ends. No extra package is needed. With Termux selected as the default, `paxri exec phone -- uname -a` and `paxri exec --pipe phone -- cat` run in Termux. To speed up repeated commands, Paxri keeps a helper running for 60 seconds after the last command ends. Each command runs in its own process. The **Remote terminal** permission covers all Android shells, including Termux. If Android blocks a background launch, the **Termux** page links to system settings.

To show an X11 program running in Termux on your computer, run `paxri shell -X phone --shell termux` on the computer. You can also enable **X11 forwarding** in **Settings → Terminal → Forwarding** and open a new session with Termux as the phone’s default shell. Android’s built-in shell and Termux both support [X11 and SSH agent forwarding](docs/usage.md#x11-and-ssh-agent-forwarding). Update both devices together for X11 forwarding. Paxri automatically compresses X11 data when it saves space. On Windows, Paxri starts a private VcXsrv without opening command windows for keyboard setup.

On desktop and Android, **Settings → Interface → Terminal appearance** uses one **Font size** for the text and grid. The default is 15 px. **Line height** defaults to 1.2× the font size and **Cell width** to 0.6×. At 15 px, each cell is 9 px wide and 18 px tall. A regional indicator such as 🇸, a flag such as 🇺🇸 and a combined emoji such as 👩🏽‍💻 each occupy two terminal columns. Android uses the phone’s color emoji fonts, including COLR v1 fonts. The available emoji depend on the device.

Open **Settings → Interface** to choose **Light**, **Dark** or **System**. In light mode, the logo has a transparent background. Desktop tabs run across the top by default. Set **Tab bar position** to **Left** to move tabs into the sidebar. The title bar then shows the logo and Paxri name on the left on Windows and in the center on macOS. Linux shows the logo on the left.

Tabs expand and fade in when opened. When a tab closes, it fades out and nearby tabs slide into the gap. Enable reduced motion in your system settings to skip these transitions.

Drag a tab to reorder it. Hold it near either end of an overflowing tab list to scroll. Move closer to the edge to scroll faster. Nearby tabs slide aside and the dragged tab settles into place when you release the left mouse button. If the window misses the release, the tab settles at its last drag position before the next click. Press **Esc** during the drag to return it to its original position.

Open **Settings → About Paxri**. The icon beside the version changes as you update. Select the circular arrow to check for updates and the down arrow to download. A ring and percentage show progress. After verification, select the circled up arrow to restart and update on desktop or open the Android installer. Automatic downloads also wait for you to start installation.

Android checks for updates silently. You can also download and install updates from the icon beside your device name at the bottom of the Android navigation drawer or the desktop **Devices** sidebar.

If the desktop asks to stop active work, **Stop and update** ends sessions hosted on this device and interrupts transfers and forwarded connections. Choose **Cancel** to keep working and install later. Automatic checks use **Stable** by default. Select **Dev** to follow development builds. Paxri shows the build time in UTC and only offers later builds that do not lower the app version. **Reset app settings** restores interface and terminal preferences without removing paired devices.

## Documentation

| Guide | Topics |
| --- | --- |
| [Installation and upgrades](docs/installation.md) | Downloads, checksums, Android, Docker and services |
| [Using Paxri](docs/usage.md) | Pairing, terminal sessions, file transfers and forwarding |
| [Configuration](docs/configuration.md) | Profiles, keys, settings and examples |
| [Connectivity](docs/connectivity.md) | Direct paths, relays, TURN and diagnostics |
| [Builds](docs/builds.md) | Build from source, test, package and release |
| [Architecture](docs/architecture.md) · [Protocol](docs/native-protocol.md) | Workspace, gateway and wire formats |

Development builds are available from the [dev prerelease](../../releases/tag/dev).
