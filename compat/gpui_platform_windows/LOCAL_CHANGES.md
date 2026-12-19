# Windows GPUI patches

This is the `gpui_platform_windows` 0.3.0 backend for [GPUI](../gpui/LOCAL_CHANGES.md).

- `src/events.rs` sends direct touchscreen contacts to the terminal before Windows promotes unclaimed contacts to mouse or gesture events. Native trackpad gestures still use Direct Manipulation.
- `src/events.rs` and `src/ime.rs` finish marked text when a Windows IME ends composition. The IME's result takes priority. Switching to direct input keeps any remaining printable ASCII as ordinary text. Both completion and cancellation go through the shared composition edit API.
- Launcher activation uses the foreground permission granted by the new process and restores minimized windows at their current placement.

The desktop app starts this backend directly to keep using its own Windows manifest.
