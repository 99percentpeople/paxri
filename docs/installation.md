# Install Paxri

Download your system's package and `SHA256SUMS` from the [latest release](../../../releases/latest). Use the [dev prerelease](../../../releases/tag/dev) for development builds. Keep both files in the same directory.

On Linux, run `sha256sum -c --ignore-missing SHA256SUMS`. On macOS, compare `shasum -a 256 FILE` with the matching entry. On Windows, use `Get-FileHash -Algorithm SHA256 FILE`.

| System | Package |
| --- | --- |
| Windows on Intel or AMD | `paxri-windows-x64.zip` |
| AMD64 Linux with glibc (e.g. Debian or Ubuntu) | `paxri-linux-amd64-glibc.tar.gz` |
| ARM64 Linux with glibc (e.g. 64-bit Raspberry Pi OS) | `paxri-linux-arm64-glibc.tar.gz` |
| ARM64 Linux with musl (e.g. Alpine or OpenWrt) | `paxri-linux-arm64-musl.tar.gz` |
| Apple Silicon | `paxri-macos-arm64.tar.gz` |
| Intel Mac | `paxri-macos-amd64.tar.gz` |
| ARM64 Android | `paxri-android-arm64.apk` |

Each desktop archive includes `README.md`, `CHANGELOG.md` and this guide, `installation.md`, at its top level. Third-party licenses are in `licenses/`. On macOS they are inside `paxri.app/Contents/Resources/licenses/`.

On Windows, extract the whole ZIP into one directory. Keep `conpty.dll` and `OpenConsole.exe` beside the gateway to support mouse input and screen switching in remote terminal applications. Restart the gateway after updating those files.

To show an X11 application on a Windows desktop, install VcXsrv for the current user or for all users. Enable **X11 forwarding** in **Settings → Terminal → Forwarding**, then open a new terminal on the Linux, macOS or Android peer. The CLI accepts `paxri shell -X PEER` from PowerShell or Windows Terminal. [VcXsrv releases](https://github.com/marchaesen/vcxsrv/releases)

For SSH agent forwarding on Windows, start the **OpenSSH Authentication Agent** service or your compatible local agent and check its identities with `ssh-add -l`. Enable **SSH agent forwarding** in the same Features group for desktop terminals, or run `paxri shell -A PEER` for one CLI session. [Windows OpenSSH key management](https://learn.microsoft.com/en-us/windows-server/administration/openssh/openssh_keymanagement)

Every Linux archive includes `bin/paxri`, `bin/paxri-gateway`, and `bin/paxri-gui`, plus `install-systemd.sh` and `paxri-gateway.service` for a system service. The glibc builds target Debian 12 (glibc 2.36). The musl build targets Alpine 3.23. Opening the GUI requires a graphical session, a Vulkan driver, and the desktop runtime libraries, including Fontconfig and XKB.

## Linux desktop launcher

To install for your user, run these commands inside the extracted directory. Make sure `~/.local/bin` is on your desktop session’s `PATH`.

```sh
install -d ~/.local/bin
install -m 755 bin/paxri bin/paxri-gateway bin/paxri-gui ~/.local/bin/
install -Dm 644 share/applications/paxri.desktop ~/.local/share/applications/paxri.desktop
install -Dm 644 share/icons/hicolor/scalable/apps/paxri.svg ~/.local/share/icons/hicolor/scalable/apps/paxri.svg
```

## Android

Install `paxri-android-arm64.apk` on an ARM64 device running Android 10 or later with Vulkan support. Open **Devices** and tap **+** to scan a computer’s pairing QR code or enter an invitation. The APK includes the [CLI for Paxri terminals](usage.md#android-cli). [Android controls](usage.md#android-controls)

## Upgrading

Open **Settings → About Paxri**. If the channel has no signed manifest yet, use **View downloads**. You can also review the [release notes](../CHANGELOG.md).

1. Select the down arrow to download the update or enable **Download updates automatically**. Paxri verifies the signed manifest, package size and SHA-256 digest. You can keep working while it downloads.
2. Select the circled up arrow beside **Restart to update** on desktop or **Install** on Android. Paxri checks the local package again before installation.

You can also use the same two icons beside your device name in the Android navigation drawer or the desktop **Devices** sidebar.

Paxri asks before closing active terminal tabs. Desktop also asks if the gateway has active work. Choose **Cancel** to keep working and retain the verified download. On desktop, **Stop and update** ends all sessions hosted on this computer, including detached sessions. It interrupts transfers and disconnects forwarded connections. You can reopen remote shells from **Sessions** while the peer gateway keeps them alive.

On desktop, Paxri restarts after installation. The updater needs a complete installation in a writable directory and the system `tar` utility. It replaces the CLI, gateway and desktop together, including the ConPTY files on Windows or the entire app bundle on macOS. The gateway restarts if it was running. Services managed by an external launcher require a manual upgrade.

On Android, select **Close tabs and update** if terminal tabs are active. Grant permission to install from Paxri if prompted, then tap **Install** again. Confirm the update in the Android installer. The APK must match the installed signing certificate. Canceling the Android installation prompt leaves terminal tabs connected.

The CLI has no standalone update command. For a headless installation, download the matching [release archive](../../../releases/latest), stop the gateway and replace the CLI and gateway together. Restart the gateway and run `paxri --version` and `paxri gateway status` to check the installation.

For a manual app upgrade, use **View downloads**.

- **Desktop** · End or save active work before stopping the gateway. Close the app and replace all three programs together. Start the gateway from the new directory. Check `paxri gateway status` for a service pointing to an older installation.
- **Android** · Install over an existing release or official dev build to keep pairings. Local and preview APKs use a different key. Uninstalling the old app clears its data and requires pairing again.
- **Docker** · Keep the same Compose project and data volume. See [Docker on Linux](#docker-on-linux).

## Headless ARM64 musl installation

All three programs in the ARM64 musl archive use the system loader at `/lib/ld-musl-aarch64.so.1`. The CLI and gateway also need `libgcc_s.so.1`, provided by `libgcc` on Alpine and `libgcc1` on OpenWrt 25.12. On a router, extract just these two programs to persistent storage. From an unprivileged account with a writable home directory, start the gateway and print the pairing code.

```sh
bundle=paxri-linux-arm64-musl
tar -xzf "$bundle.tar.gz" "$bundle/bin/paxri" "$bundle/bin/paxri-gateway"
"$bundle/bin/paxri" gateway start
"$bundle/bin/paxri" pair code
```

Keep the gateway account’s configuration directory on persistent storage so that its identity and pairings survive a reboot.

## Desktop and per-user gateway

Extract the complete archive. On Windows double-click `paxri-gui.exe`. On macOS open `paxri.app`. The macOS application is ad-hoc signed and distributed outside the App Store. On Linux run `bin/paxri-gui` in a graphical session. The GUI starts a per-user gateway if needed. The default startup policy keeps it running after the desktop closes. Keep the CLI, GUI, and gateway together so the clients can find the gateway executable.

For a headless per-user installation, run `paxri gateway start`. Use `gateway status`, `stop`, or `restart` to manage it. Commands below assume the directory containing the binaries is on PATH. In PowerShell you can use `.\paxri.exe` in the extracted directory. In a Unix archive you can use `./bin/paxri`.

The CLI and GUI share `config.toml` and a sibling `device.key`. The default directory is `$XDG_CONFIG_HOME/paxri` (usually `~/.config/paxri`) on Linux, `~/Library/Application Support/paxri` on macOS, and `%LOCALAPPDATA%\paxri` on Windows.

On upgrade, paxri renames the old default `node.toml` to `config.toml` and its active journal to `log.jsonl`. The migration carries over the associated SQLite rows, directory cache and IPC hint. Previously registered startup commands can still refer to the old filename. If both TOML files exist, each remains a separate profile. Run `paxri config init ./config.toml` to initialize a fresh profile or migrate a stopped installation before starting its service. Stop the gateways using the directory before copying the profiles and `state.db` together. Keep the TOML filenames to retain learned peer addresses and pending unpair deliveries.

### Device key storage

Paxri stores the private key in macOS Keychain, Linux Secret Service or Windows Credential Manager under the gateway account. Windows credentials stay on the local computer. Android uses a credential store backed by Android Keystore and encrypted app preferences. With these stores, `device.key` holds only a reference and the full public device ID. Copying this file alone cannot restore the private key.

Linux needs a session bus and an unlocked, persistent default collection. A new Unix identity without a platform store uses an owner-only file (`0600`). This includes headless Linux without Secret Service and Unix gateways running as root. A locked store or a missing entry for an existing reference stops startup. Restore access and retry. If the credential is permanently lost, revoke the old device on its peers and pair a fresh profile.

The Android app, a user-managed desktop gateway and `paxri identity FILE` can upgrade an existing 32-byte key in place. Paxri verifies the full device ID before replacing the file. Pairings stay valid. Older binaries cannot open the new format. Stop other gateways before upgrading. Read-only files, symbolic links and hard links are left in place. A standalone gateway with an explicit `--key` only reads the file.

### Gateway startup

To inspect or change startup policy use **Settings → Gateway → Startup behavior** or the CLI:

```sh
paxri gateway startup
paxri gateway startup gui
```

| Mode | Startup behavior |
| --- | --- |
| `manual` | Start explicitly with `paxri gateway start` or from the desktop; CLI commands exit with a reminder when stopped |
| `gui` | Start on demand when the desktop app opens or a CLI command runs, the default |
| `temporary` | **While the app is open** gives the GUI a private gateway until its last window closes. A CLI command can own the same profile after the GUI exits |
| `login` | Start when the current user signs in |
| `system` | Start at boot with the configured user identity and OS registration privileges |

For a temporary issuer, run `paxri --oneshot --profile FILE pair listen`. To print the invitation in advance, run `paxri --oneshot --profile FILE pair code`, then start the listener with the same profile before the code expires. A new request needs a live listener or gateway on the issuing device.

To pair a fresh profile, run `paxri --oneshot --profile FILE pair join "PAIRING_CODE"` and approve on the issuing device. The command creates the profile and its sibling `device.key` if needed, waits for approval and prints the saved alias.

For a script, run `paxri --oneshot exec --pipe PEER -- PROGRAM` or `paxri --oneshot connect PEER TARGET`. Add `--profile FILE` to select a paired profile with its own sibling `device.key`. Keep the gateway executable beside the CLI. The child uses a private pair of Unix FIFOs or a single Windows named pipe. The launcher creates and removes the FIFO names automatically. The child sends diagnostics to the [platform log](connectivity.md) and returns startup errors over its private pipe. The CLI’s standard streams carry command input and output. A busy key reports an error, including when another one-shot command owns it. For independent CLI processes or a CLI and GUI using the same profile concurrently, use a resident gateway.

In desktop settings, switches and selections save as soon as you change them. The device name saves when you press Enter or leave the field. Network server selections save when you toggle a suggestion, remove a tag or add a custom URL. You can rename the device while its gateway is stopped. The gateway uses the saved name the next time it starts. Clear the device name to use the computer name. Choose **Reset** in the relay dropdown to restore automatic selection.

In **Settings → Network**, node directory changes take effect immediately. Changes to UPnP, proxy and VPN bypass, relay selection and TURN settings take effect at the next gateway start. Restarting disconnects active sessions. **Open config file** opens the selected node’s TOML with the system default application for that file type, including when its gateway is stopped.

A gateway configured for system startup preserves the format of its existing key. Login keyrings and user credentials may be unavailable before sign-in. For an already protected profile, use login startup if the service cannot unlock the key. Changing the startup mode never exports a stored credential to disk.

Choose **At system startup** or run `paxri gateway startup system` from your regular account. Approve the operating system prompt when requested. Canceling authorization keeps the previous startup setting. Changing or removing a protected startup entry can also require approval.

Linux uses a systemd user service and asks logind to enable lingering when necessary. If a headless machine has no authentication agent, an administrator can run `loginctl enable-linger USER` for the gateway account. Then select system startup as that user. Changing startup modes leaves lingering enabled because other user services can depend on it. macOS asks for administrator authorization to install or remove a LaunchDaemon. The job runs as the profile owner.

Windows supports the ordinary-user installation without an administrator account. Boot-time registration requires elevation, uses Task Scheduler and stores the startup helper under Program Files. A Windows S4U task has limited access to user-encrypted files and authenticated network shares. On Windows, `paxri gateway status` and **Settings → Gateway → Gateway details** show the running executable and check the actual Task Scheduler registration, even when the gateway is stopped. The report identifies disabled or missing tasks and startup paths pointing to another installation. A client opened from a new folder reuses the running gateway for the same profile. To switch the running executable, use `paxri gateway restart` from the desired folder. To update the login or boot task, select the startup mode again or run `paxri gateway startup login` or `paxri gateway startup system` there.

An elevated Windows administrator starts a gateway worker with a restricted user token. A LocalSystem service continues to serve ports. Configure a regular Windows service account for shell and file access. A Unix gateway running as root launches each command in a child that drops supplementary groups and switches to a non-root UID and primary GID. Use `paxri-gateway --shell-uid UID` with the other gateway arguments to select the account explicitly. Otherwise the gateway uses the first non-root identity among the real UID, profile owner and invoking sudo user. Use a regular account with a working home directory and shell. Without a safe user identity, remote commands remain unavailable. A root gateway does not host file transfers or desktop socket forwarding.

## Resident IPC transport

On Linux and macOS, choose **Settings → Gateway → Resident IPC transport** or run the following commands. The preference applies at the next resident start. Restarting disconnects active sessions.

```sh
paxri gateway ipc-transport fifo
paxri gateway restart
paxri gateway status
```

On Unix, `paxri gateway status` shows the active transport. Run `paxri gateway ipc-transport` to read the saved choice. Use `socket` to restore the default. The preference is stored as `ipc_transport = "fifo"` or `"socket"` in `[gateway]`. For an externally launched gateway, `paxri-gateway --ipc-transport fifo --config ./config.toml --key ./device.key` overrides the preference for that run. Use the service manager to restart an installed service.

The same `--ipc PATH` or `PAXRI_IPC` selects either transport. In FIFO mode this path is a gateway-owned directory, even when its name ends in `.sock`. Independent clients can connect simultaneously. The parent directory must allow the gateway to create FIFOs. A mode-0750 parent can grant the gateway's group access. Windows uses its native local named pipe. Temporary gateways use private pipes.

## Standalone gateway

Pair the device first, for example with `paxri --oneshot --profile ./config.toml pair listen`. Stop the provisioning gateway. Start the standalone executable with the same profile and key.

```sh
paxri-gateway --no-ipc --config ./config.toml --key ./device.key
```

The gateway runs in the foreground. It starts configured forwarding rules and serves authenticated terminal, file and forwarding requests from paired devices. It skips the local socket or named pipe and ignores `PAXRI_IPC`. New pairing requests are declined, including those using a previously issued code. Stop it with Ctrl+C or the service manager before reopening the profile for management.

## Remote terminal tools

On Windows, the default PowerShell opened by paxri uses UTF-8 for console input, console output and text sent to native programs. This applies to interactive shells and `exec -c`, including `--pipe`. A program started explicitly with `exec -- PROGRAM` uses its own encoding. Binary pipe output passes through unchanged.

GUI terminals, `paxri shell`, and both forms of `paxri exec` share the host gateway’s session environment. A resident gateway with shared IPC adds the directory containing its companion CLI and then the profile’s `tools/bin/` directory to the child’s command search path. The system PATH and shell configuration files stay untouched. A gateway-only installation can still host shells and use tools already on its PATH.

- Gateways with shared IPC set `PAXRI_IPC`. Private and standalone gateways clear it for hosted commands. The value identifies the host gateway’s Unix socket, FIFO directory or Windows pipe, including when multiple gateways run on the same computer.
- `PAXRI_CALLER_ID` is the full paired device ID of the computer that opened this session. Inside a Unix terminal, `paxri cp ./build.log "${PAXRI_CALLER_ID}:Downloads/"` sends a file back to that computer. In PowerShell, use `paxri cp .\build.log "${env:PAXRI_CALLER_ID}:Downloads/"`.

To add a tool, place a native executable (or an executable script with a shebang on Unix) in `tools/bin/` next to the host’s active `config.toml`. Create this directory if needed. Open a new session to pick it up. For example, an independently installed `paxri-inspect` or `paxri-inspect.exe` can be called as `paxri exec home -- paxri-inspect`. Arguments and the tool’s exit status follow the normal `exec` behavior.

An extension runs as the gateway account in its OS session. A desktop tool needs access to the intended graphical session and the platform’s screen capture or accessibility permissions. With a PNG-producing `paxri-screenshot` installed, a caller can capture its output directly:

```python
import subprocess

png = subprocess.run(
    ["paxri", "exec", "--pipe", "home", "--", "paxri-screenshot"],
    capture_output=True, check=True,
).stdout
```

The byte string can be passed directly to an image consumer. Diagnostics go to stderr. The same mode accepts a shell script through `-c`.

## Docker on Linux

The image includes the CLI and gateway. Download `compose.yaml` and `build.env` from the same release. The environment file pins the exact image from that build. Run Compose in that directory.

```sh
docker compose --env-file build.env up -d --wait
docker compose exec gateway paxri status
docker compose exec gateway paxri pair code
docker compose logs -f gateway
```

Without `build.env`, Compose defaults to the `dev` tag. Set `PAXRI_VERSION=0.1.0` or `PAXRI_VERSION=latest` in the project’s `.env` for a specific release or the latest stable version. To update a running `dev` installation, run `docker compose pull` and `docker compose up -d --wait`. The registry serves AMD64 and ARM64 from the same tag.

Compose uses the host network and hostname on native Linux. A forward to `127.0.0.1` can reach the host’s loopback services. Remote terminals run the container’s shell as UID/GID `10001:10001`. The named volume at `/var/lib/paxri` holds the identity, peers, and configuration. Reuse the same Compose project name across upgrades. Removing the volume removes that device identity. A container cannot open a key bound to a desktop credential store. For a portable file-based identity, stop its old gateway, mount the whole directory containing both `config.toml` and `device.key`, allow UID 10001 to write the directory, and keep the key private.

### Offline or local image

Download the Docker `.tar.gz` for the target CPU. Save the matching `compose.yaml` and `build.env` alongside it. Actions groups these files in `paxri-build-info`. For example, on ARM64 run:

```sh
docker load -i paxri-docker-linux-arm64.tar.gz
docker compose --env-file build.env up -d --pull never --wait
```

To build from source and use the same Compose file:

```sh
docker build -t ghcr.io/99percentpeople/paxri:local .
PAXRI_VERSION=local docker compose up -d --pull never --wait
```

### Manage the container from a host client

The simplest management command is `docker compose exec gateway paxri`. To use an installed CLI or GUI on native Linux, share a local socket directory with the gateway:

```sh
mkdir -p "$HOME/.local/share/paxri"
sudo install -d -o 10001 -g "$(id -g)" -m 2750 "$HOME/.local/share/paxri/docker-ipc"
```

Add a bind mount for `${HOME}/.local/share/paxri/docker-ipc:/run/paxri` to the gateway's Compose volumes. Recreate the container, then set `PAXRI_IPC="$HOME/.local/share/paxri/docker-ipc/gateway.sock"` in the host client environment. Members of the socket group can manage this gateway.

## Linux system service

From an extracted Linux archive run:

```sh
sudo ./install-systemd.sh
sudo -u paxri /usr/local/bin/paxri pair code
journalctl -u paxri-gateway -f
```

From a source checkout, run `python3 compat/prepare.py`, then build with `cargo --config packaging/distribution.toml build --locked --profile distribution` and run `sudo ./packaging/linux/install-systemd.sh ./target/distribution`. The installer registers `paxri-gateway.service` under a dedicated `paxri` account. It uses `/etc/paxri` for the key and configuration, `/var/lib/paxri` as the home directory, and `/run/paxri/gateway.sock` for local management. Add authorized operators to the `paxri` group and sign in again. To disable boot startup and stop the service, run `sudo systemctl disable --now paxri-gateway`.

To run a separate node for your user, give the CLI its own configuration and socket.

```sh
state_dir="$HOME/.local/share/paxri/node"
install -d -m 0700 "$state_dir"
./bin/paxri --ipc "$state_dir/gateway.sock" gateway start --config "$state_dir/config.toml"
./bin/paxri --ipc "$state_dir/gateway.sock" status
./bin/paxri --ipc "$state_dir/gateway.sock" gateway stop --config "$state_dir/config.toml"
```

Pass the same `--ipc` to the CLI. For macOS and Windows system-service templates and OS integration details, see [Architecture](architecture.md).
