//! Frontend-independent chat contracts.

pub mod types;

pub mod checkout;
pub mod external;

pub mod history;
pub mod html_render;

pub mod tool_input;

pub mod context;

pub mod voice;

#[cfg(feature = "runtime")]
pub mod runtime;

pub mod state;

/// Shared native chat display model; available without the runtime feature.
pub mod transcript_model;
