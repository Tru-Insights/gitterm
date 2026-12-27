//! Work rules and read-only services shared by frontends.

pub mod documents;
pub mod pr_actions;
pub mod summary;

pub mod state;

pub mod catalog;

#[cfg(feature = "runtime")]
pub mod pr_live;

#[cfg(feature = "runtime")]
pub mod pr_discovery;

pub mod pr_created;

pub mod worktrees;

#[cfg(feature = "agent-host")]
mod pr_task_inputs;

#[cfg(feature = "runtime")]
pub mod pr_watch;

#[cfg(any(feature = "agent-host", all(test, feature = "runtime")))]
pub mod pr_watch_delivery;
