# GPUI wgpu renderer

The patch applies to `gpui_renderer_wgpu` 0.3.0. Both Android and Linux use this renderer.

- `Cargo.toml` declares the rasterizer dependencies and ICU emoji properties used by the [Android font fallback patch](../../mobile/android/patches/README.md). The Android build overrides this patched source, not the original registry release.
