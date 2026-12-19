# GPUI core patches

The patch applies to the official `gpui` 0.3.0 release. Desktop and Android select this same package through the workspace patch.

- `src/gestures.rs` and `src/window.rs` preserve Android's immediate vertical scrolling while rejecting small movements as taps, and offer a horizontal `TouchDragEvent` once a pending touch crosses `touch_slop` along the horizontal axis so gestures like the mobile navigation drawer can claim horizontal drags without interfering with taps or vertical scroll containers.
- `src/input/composition.rs` and `src/platform.rs` expose shared preedit, commit, and cancellation edits for native IME adapters. Cancellation never deletes an unrelated selection, and editors can restore their pre-composition text and selection.
- `src/app.rs` uses `scopeguard` for entity leases because `std::mem::DropGuard` is unstable on Rust 1.98.1. It exposes `open_window_sync` with the same shutdown check as `open_window` for native dialog ownership, tab transfers and Android window attachment. The width cache lifetime fix is now upstream.
- `src/text_system/line_layout.rs` places fixed-width base glyphs on exact cell boundaries and preserves combining marks' offsets when terminal text changes weight.
- `src/elements/text.rs` refits truncated single-line labels against the final layout width so tabs, menus, and lists keep their ellipsis.
- `src/window/tooltip.rs` preserves cursor and element anchors, four preferred sides, automatic flipping, and viewport clamping for desktop tooltips. Builders that do not request placement keep the upstream behavior.
- `src/interactive.rs` and `src/window.rs` let the desktop backends offer raw touchscreen contacts to the terminal before promoting unclaimed contacts to pointer or gesture events. Android continues to use GPUI's separate `TouchEvent` path. The terminal can also ask the native backend to hide the pointer until it moves.
- `src/elements/div.rs` adds scroll animation to tracked views. These views can animate discrete wheel input and programmatic page steps, cancel on direct input, and honor reduced motion.
- `src/window.rs` tracks the active pointing device across keyboard input so scrollbars can arbitrate touch and cursor hits.
- `src/window.rs`, `src/scene.rs` and `src/path_winding.rs` support painting an overlay at an animated scale around an anchor. Layout, scrolling and input keep their final geometry during the transition.
- Small controls can request a shorter horizontal drag threshold for the current touch contact without changing vertical scrolling or the thresholds of other controls.
- Window activation can carry the desktop launcher’s token when bringing an existing window forward.
- Mobile controls can observe individual GPUI touch contacts through a window listener before gesture recognition. This preserves multi-finger terminal chords while the standard recognizer handles scrolling.
