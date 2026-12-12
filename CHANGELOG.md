# Release notes

## 0.1.0

The first paxri release brings the desktop app, CLI, gateway and Android client together.

### Highlights

- Pair computers by invitation code or scan a QR code on Android. Approve each device on the host.
- Open a remote shell, detach and resume it from **Sessions**. Forward X11 or an SSH agent from a desktop.
- Copy files and directories with `paxri cp`. Run scripts with separate input, output and error streams using `paxri exec --pipe`.
- Forward TCP and UDP ports in either direction. Manage rules from either paired device.
- Inspect direct, relay and TURN routes with live throughput and round-trip time charts.
- Check for signed updates from **Settings → About paxri**. Choose stable or rolling builds and opt into automatic downloads.

### Before you upgrade from a rolling build

- Replace the CLI, GUI and gateway together. Restart the gateway to use the new binaries. Restarting ends active sessions.
- An existing default `node.toml` moves to `config.toml` when the new file is absent. Back up the profile directory with the gateway stopped. Keep `device.key` private.
- The ARM64 APK requires Android 10 or later and Vulkan. It uses the same signing key as signed rolling builds. A development-signed APK cannot be upgraded in place to this build.
- The macOS app uses an ad-hoc signature. The Windows package is a portable ZIP.

Pair only trusted devices. Approval grants shell, file and port forwarding access as the gateway account.
