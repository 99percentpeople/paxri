# GPUI macros

`gpui-macros` 0.3.0 uses `trim_prefix` in its inspector derive. Use `strip_prefix` with the original string as the fallback on Rust 1.98.1. This removes at most one leading space.
