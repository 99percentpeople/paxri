# Windows GPUI patches

This is the published `gpui-pre-windows` 0.3.6 backend from the same Zed snapshot as [`gpui-pre`](../gpui-pre/LOCAL_CHANGES.md).

- `src/events.rs` sends direct touchscreen contacts to the terminal before Windows promotes unclaimed contacts to mouse or gesture events. Native trackpad gestures still use Direct Manipulation.
- `src/events.rs` and `src/ime.rs` finish marked text when a Windows IME ends composition. The IME's result takes priority. Switching to direct input keeps any remaining printable ASCII as ordinary text. Both completion and cancellation go through the shared composition edit API.
- `src/directx_renderer.rs` embeds the HLSL sources used for debug rendering so a preview executable can start without its build checkout.
- Launcher activation uses the foreground permission granted by the new process and restores minimized windows at their current placement.

The desktop app starts this backend directly to keep using its own Windows manifest.
