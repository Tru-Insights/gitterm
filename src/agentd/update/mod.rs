//! macOS package verification and durable agent update state.

pub mod files;
pub mod package;
pub mod receipt;
mod stores;

pub use stores::{selfcheck, store_support};
