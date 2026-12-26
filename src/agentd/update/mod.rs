//! Signed package verification and the supervised agent update transaction.

mod activation;
mod arm;
pub(super) mod driver;
pub mod files;
mod guard;
pub mod package;
pub mod paths;
pub mod receipt;
mod stores;
mod supervisor;

pub use activation::{apply_update, automatic_id, installed_agent_running, rollback, stage};
pub(super) use activation::{candidate_commit, startup, StartupMode};
pub use guard::run as run_guard;
pub use stores::{selfcheck, store_support};
