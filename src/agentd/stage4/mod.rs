//! Stage 4 (TRU-150): the agent keeps the desktop's settings, device
//! presentation, connections, Work jobs and review marks. This module holds
//! the shared kernel: record files that keep unknown keys, one bounded
//! writer per store, per-handoff receipts, the local client floor and the
//! local principal of a request. Slice 1 is dormant: nothing is advertised,
//! no handoff runs and the floor is empty.

pub mod cli;
pub(super) mod connection_credentials;
mod connections;
pub(super) mod connections_rpc;
pub mod floor;
pub mod host;
pub mod host_settings;
pub mod import_d;
mod import_n;
pub mod import_p;
pub mod presentation;
pub mod principal;
pub mod receipt;
pub(super) mod relay;
mod review_marks;
pub(super) mod review_marks_rpc;
pub mod rpc;
pub mod settings_split;
pub mod store;
mod work_documents;
mod work_jobs;
mod work_notes_jobs;
pub(super) mod work_rpc;
pub mod writer;

pub(super) fn check_update_connections(root: &std::path::Path) -> anyhow::Result<()> {
    connections::check_update_store(&root.join(connections::STORE))
}

/// The Stage 4 writer lock in the agent root; every handoff and store
/// write runs under it.
pub const WRITER_LOCK: &str = ".stage4-state.lock";
/// The writer lock inside each store directory.
pub const STORE_LOCK: &str = ".stage4-store.lock";

#[cfg(test)]
mod import_d_tests;
#[cfg(test)]
mod import_n_tests;
#[cfg(test)]
mod import_p_tests;
#[cfg(test)]
mod relay_tests;
#[cfg(test)]
mod review_marks_tests;
#[cfg(test)]
pub(super) mod rpc_tests;
#[cfg(test)]
mod tests;
