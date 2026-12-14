//! Stage 4 (TRU-150): the agent keeps the desktop's settings, device
//! presentation, connections, Work jobs and review marks. This module holds
//! the shared kernel: record files that keep unknown keys, one bounded
//! writer per store, per-handoff receipts, the local client floor and the
//! local principal of a request. Slice 1 is dormant: nothing is advertised,
//! no handoff runs and the floor is empty.

pub mod floor;
pub mod principal;
pub mod receipt;
pub mod store;
pub mod writer;

/// The Stage 4 writer lock in the agent root; every handoff and store
/// write runs under it.
pub const WRITER_LOCK: &str = ".stage4-state.lock";

#[cfg(test)]
mod tests;
