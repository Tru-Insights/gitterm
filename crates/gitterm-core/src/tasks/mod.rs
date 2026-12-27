pub mod model;
pub use model::*;

pub mod progress;

#[cfg(feature = "runtime")]
mod handoff;
#[cfg(feature = "runtime")]
pub use handoff::task_handoff_prompt;

#[cfg(feature = "runtime")]
pub mod state;

#[cfg(feature = "runtime")]
pub mod store;
#[cfg(feature = "runtime")]
pub use store::{TaskStore, TaskStoreError, WorkerRecoveryEvidence, WorkerRecoveryTarget};

mod validation;
pub use validation::*;

#[cfg(feature = "agent-host")]
pub use crate::task_worktree::validate_branch;

#[cfg(all(feature = "agent-host", not(test)))]
pub(crate) use crate::atomic_file::replace_file_atomically;
