# Android GPUI patches

Each directory is named after the Cargo package it modifies. The Android build applies these platform patches to a copy of the locked upstream source. Rust and Java both build from the patched copy of `gpui-mobile`. The [shared GPUI core](../../../compat/gpui/LOCAL_CHANGES.md) handles touch scrolling. The Android renderer patches apply on top of the [shared COLR v1 renderer](../../../compat/gpui_renderer_wgpu/LOCAL_CHANGES.md). [Build script](../build.py) · [Dependency lockfile](../../../Cargo.lock)

| Package | Patch | Purpose |
| --- | --- | --- |
| `gpui-mobile` | [hardware-shortcuts.patch](gpui-mobile/hardware-shortcuts.patch) | Give the focused view a chance to handle Ctrl shortcuts before forwarding printable input. |
| `gpui-mobile` | [frame-pacing.patch](gpui-mobile/frame-pacing.patch) | Coordinate frame requests with Android vsync during dragging and scrolling. |
| `gpui-mobile` | [ime-composition.patch](gpui-mobile/ime-composition.patch) | Let the app configure the input field and receive IME edits in order. Route the focused field's preedit, commit, and cancellation through GPUI. Deliver the keyboard's Done action as Enter and Back as Escape. |
| `gpui-mobile` | [activity-recreation.patch](gpui-mobile/activity-recreation.patch) | Bind the dispatcher and frame clock to the current NativeActivity so its window can reopen in the same process. |
| `gpui-mobile` | [system-appearance.patch](gpui-mobile/system-appearance.patch) | Read Android night mode when opening a window so its first frame uses the current system theme. |
| `gpui-mobile` | [pointer-input.patch](gpui-mobile/pointer-input.patch) | Route primary mouse drags through the touch recognizer and deliver mouse hover, auxiliary buttons, and wheel input to GPUI. |
| `gpui-mobile` | [volume-keys.patch](gpui-mobile/volume-keys.patch) | Return volume up, down and mute to Android, including key releases and repeats. A page that needs a volume key can handle it in its Android view. |
| `gpui-mobile` | [system-emoji.patch](gpui-mobile/system-emoji.patch) | Let Paxri select the system emoji and flag fonts instead of probing for a bundled bitmap font. |
| `gpui_renderer_wgpu` | [font-fallback.patch](gpui_renderer_wgpu/font-fallback.patch) | Keep symbol-only faces in explicit fallback lists and match the closest available weight. Prefer a covering color face for emoji presentation, including VS16, while preserving the normal fallback order for text. |
| `gpui_renderer_wgpu` | [batch-glyph-uploads.patch](gpui_renderer_wgpu/batch-glyph-uploads.patch) | Combine new glyphs into one GPU upload per changed glyph texture per frame when opening text-heavy pages. |

When adding a patch, list it in `PATCH_SERIES` in application order. When updating a dependency, reapply its series to the new upstream source and run `python3 mobile/android/build.py` from the repository root.
