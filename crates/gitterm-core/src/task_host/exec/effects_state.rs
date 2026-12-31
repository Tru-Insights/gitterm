//! S1 runtime state, never a persisted source of caller authority.
use super::effects::ExecutorEffect;
use crate::{codex_runner::CodexStop, preview::service::AuthorizedTargets};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};
#[derive(Default)]
pub struct EffectsState {
    #[cfg(test)]
    pub(super) adoption_resolution_hook: Option<Box<dyn Fn(bool) + Send + Sync>>,
    pub prs: Option<std::sync::Arc<crate::work::pr_watch::LivePrs>>,
    pub worktree_cleanups: HashSet<String>,
    /// Preview composition supplies the same scoped root as ServiceContext.
    /// Production composition leaves this empty; S5 owns its store lock.
    pub preview: Option<std::sync::Arc<crate::preview::Preview>>,
    /// The same validated fixture roots used to build ServiceContext.
    pub fixtures: Vec<PathBuf>,
    pub(super) shut_down: bool,
    pub(super) own_tasks: HashSet<String>,
    pub(super) own_delegations: HashMap<String, AuthorizedTargets>,
    pub(super) runs: HashMap<String, CodexStop>,
    pub(super) worker_callers:
        HashMap<crate::task_commands::WorkerPreparationId, crate::delegation_state::Caller>,
    pub(super) outbox: Vec<ExecutorEffect>,
}
