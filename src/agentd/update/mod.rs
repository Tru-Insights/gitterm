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

pub(super) use activation::PackageFailedBefore;
pub use activation::{
    apply_staged_update, apply_update, automatic_id, installed_agent_job, installed_agent_running,
    installed_pair_usable, needs_first_install, reset_for_first_install, resumes_staged_transition,
    rollback, stage,
};
pub(super) use activation::{candidate_commit, startup, StartupMode};
pub use guard::run as run_guard;
pub use stores::{selfcheck, store_support};
