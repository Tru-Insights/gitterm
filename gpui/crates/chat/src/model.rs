//! Compatibility exports for the shared chat display model.
pub use gitterm_core::chat::transcript_model::model::*;

#[path = "roster.rs"]
pub mod roster;
#[cfg(test)]
#[path = "subagent_tests.rs"]
pub(crate) mod subagent_tests;
