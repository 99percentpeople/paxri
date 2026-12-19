# GPUI wgpu renderer

The patch applies to `gpui_renderer_wgpu` 0.3.0. Both Android and Linux use this renderer.

- In `src/cosmic_text_system.rs`, try the selected face's COLR v1 glyph before Swash. Other formats and failed paints continue through the existing Swash path.
- `src/cosmic_text_system/colr.rs` traverses the selected glyph with Skrifa. It draws the outlines, transforms, clips, gradients and composite layers with tiny-skia. Bounds and pixels use the same device scale and subpixel offset. The resulting straight RGBA image reuses GPUI's pending glyph image cache, BGRA conversion and texture atlas.
- `Cargo.toml` declares the rasterizer dependencies and ICU emoji properties used by the [Android font fallback patch](../../mobile/android/patches/README.md). The Android build overrides this patched source, not the original registry release.

On Linux, run `cargo test --locked -p paxri-gui --bin paxri-gui colr_v1` to check a glyph with no base outline, a translated layer and partial transparency. The [test font](../../apps/paxri-gui/tests/fonts/colr-v1.py) is synthetic and is not part of the app.
