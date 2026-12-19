# Linux GPUI patches

This is the `gpui_platform_linux` 0.3.0 backend for [GPUI](../gpui/LOCAL_CHANGES.md).

- `src/linux/platform.rs` uses `strip_prefix` for compatibility with Rust 1.98.1.

- `src/linux/touch.rs` tracks direct touchscreen contacts. The Wayland seat and X11 input handlers offer contacts to the terminal before falling back to taps, scrolling, or pinch.
- Wayland and XInput trackpad pinch updates compute relative step ratios (`scale / previous - 1.0`) rather than raw differences, matching touchscreen pinch, macOS, and Windows.
- The X11 feature also enables `gpui/x11`, so the core can choose the X11 backend when only `DISPLAY` is set.
- XIM and Wayland use the shared composition edit API. XIM clears leftover preedit on `PreeditDone`. Wayland applies commit and preedit together on `done` and drops pending edits on focus loss.
- Wayland consumes the new launcher’s XDG activation token on the existing surface. X11 sends a launcher activation request with the startup timestamp when available.
