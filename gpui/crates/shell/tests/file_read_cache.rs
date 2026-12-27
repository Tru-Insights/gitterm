// Run the shared cache's unit tests under GPUI's dependency resolution, like
// codex_trust.rs. Core's agent-host feature belongs to the included source.
#[allow(unexpected_cfgs)]
#[path = "../../../../crates/gitterm-core/src/file_read_cache.rs"]
pub mod file_read_cache;
