//! UI-free chat transcript projection shared by native front ends.
//!
//! The session reducer owns canonical conversation state; this module preserves
//! the display rows, envelopes and intent adapter used by the GPUI front end.

pub mod adapter;
pub mod cards;
pub mod composer;
pub mod delegation;
pub mod events;
pub mod imported;
pub mod intents;
pub mod interactions;
pub mod markdown;
pub mod model;
pub mod pickers;
pub mod tool_runs;
pub mod turns;

pub mod display;
pub mod recording;
