# Performance and Rendering Tuning

This document described the Iced desktop's rendering pipeline, loading-state
delays and tuning knobs, all in `src/main.rs`. That desktop was deleted in
stage 2(c) of TRU-150; the document as it was is at the `iced-final-v6` tag
(see [BUILD.md](../BUILD.md)).

Current performance rules are in `AGENTS.md`, "Performance (R4 review
trigger)", with its standing budget test. `GITTERM_PERF=1` still turns on the
core content timing logs (`crates/gitterm-core/src/content.rs`).
