use super::*;

const MIGRATION: u32 = 1;
const RESTARTED: &str = "Agent restarted while this worker was active";
const LEGACY_RESTARTED: &str = "GitTerm restarted while this local execution was active";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerRecoveryTarget {
    pub task_id: String,
    pub task_index: usize,
    pub session_id: Option<String>,
    pub delegation_id: Option<String>,
    pub identity: Option<LaunchIdentity>,
    pub guarded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerRecoveryEvidence {
    Drained(WorkerExitDisposition),
    Fenced(WorkerRecoveryReason),
}

impl WorkerRecoveryTarget {
    fn fence(&self, reason: WorkerRecoveryReason) -> WorkerRecoveryFence {
        WorkerRecoveryFence {
            session_id: self.session_id.clone(),
            delegation_id: self.delegation_id.clone(),
            reason,
        }
    }

    fn check_task<'a>(&self, store: &'a TaskStore) -> Option<&'a TaskRecord> {
        store
            .tasks()
            .get(self.task_index)
            .filter(|task| task.task_id == self.task_id)
            .or_else(|| store.get(&self.task_id))
    }
}

impl TaskStore {
    pub fn has_worker_recovery_fence(&self, target: &WorkerRecoveryTarget) -> bool {
        target.check_task(self).is_some_and(|task| {
            task.worker_recovery_fences
                .iter()
                .any(|fence| same_fence(fence, target))
        })
    }

    pub fn needs_worker_recovery_migration(&self) -> bool {
        self.document.worker_recovery_version.is_none()
    }

    pub fn worker_recovery_target_for_session(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<WorkerRecoveryTarget> {
        let task_index = self
            .tasks()
            .iter()
            .position(|task| task.task_id == task_id)?;
        let task = &self.tasks()[task_index];
        let session = task
            .sessions
            .iter()
            .find(|session| session.task_session_id == session_id)?;
        if !session
            .worker
            .as_ref()
            .is_some_and(|worker| worker.guarded && worker.exit.is_none())
        {
            return None;
        }
        let delegation_id = self.delegations().iter().rev().find(|delegation| matches!(
            &delegation.child,
            DelegationChild::TaskSession { task_id: child, task_session_id: Some(session), .. }
                if child == task_id && session == session_id
        )).map(|delegation| delegation.delegation_id.clone());
        Some(WorkerRecoveryTarget {
            task_id: task_id.to_string(),
            task_index,
            session_id: Some(session_id.to_string()),
            delegation_id,
            identity: session.launch_identity.clone(),
            guarded: true,
        })
    }

    /// A single startup scan. Keep only the rows that need process evidence.
    pub fn worker_recovery_targets(&self) -> Vec<WorkerRecoveryTarget> {
        let legacy = self.needs_worker_recovery_migration();
        let mut delegates = HashMap::<&str, Vec<&Delegation>>::new();
        for d in self.delegations() {
            if let DelegationChild::TaskSession { task_id, .. } = &d.child {
                if d.status.is_active() || d.worker_recovery_required {
                    delegates.entry(task_id).or_default().push(d);
                }
            }
        }
        let mut targets = Vec::new();
        for (task_index, task) in self.tasks().iter().enumerate() {
            if task.executor != ExecutorTarget::Local
                || !matches!(
                    task.workspace.location,
                    WorkspaceLocationIdentity::Local { .. }
                )
            {
                continue;
            }
            let start = targets.len();
            let mut sessions = HashMap::new();
            let target =
                |session_id: Option<&str>, delegation_id: Option<&str>| WorkerRecoveryTarget {
                    task_id: task.task_id.clone(),
                    task_index,
                    session_id: session_id.map(str::to_owned),
                    delegation_id: delegation_id.map(str::to_owned),
                    identity: None,
                    guarded: false,
                };

            for session in &task.sessions {
                sessions.insert(session.task_session_id.as_str(), session);
                if session
                    .worker
                    .as_ref()
                    .is_some_and(|worker| worker.guarded && worker.exit.is_none())
                {
                    targets.push(target(Some(&session.task_session_id), None));
                }
            }
            for fence in &task.worker_recovery_fences {
                if let Some(existing) = targets[start..]
                    .iter_mut()
                    .find(|t| t.session_id == fence.session_id)
                {
                    existing.delegation_id.clone_from(&fence.delegation_id);
                } else {
                    targets.push(target(
                        fence.session_id.as_deref(),
                        fence.delegation_id.as_deref(),
                    ));
                }
            }
            if let Some(delegations) = delegates.get(task.task_id.as_str()) {
                for delegation in delegations {
                    let DelegationChild::TaskSession {
                        task_session_id, ..
                    } = &delegation.child
                    else {
                        unreachable!("indexed task-session delegation");
                    };
                    if task_session_id.is_none()
                        && verified_unstarted_queue(task)
                        && delegation.status == DelegationStatus::Requested
                    {
                        continue;
                    }
                    if let Some(existing) = targets[start..]
                        .iter_mut()
                        .find(|t| &t.session_id == task_session_id)
                    {
                        existing.delegation_id = Some(delegation.delegation_id.clone());
                    } else if legacy || delegation.worker_recovery_required {
                        targets.push(target(
                            task_session_id.as_deref(),
                            Some(&delegation.delegation_id),
                        ));
                    }
                }
            }
            if legacy
                && start == targets.len()
                && !verified_unstarted_queue(task)
                && (task.lifecycle.is_active()
                    || task.last_error.as_deref() == Some(LEGACY_RESTARTED))
            {
                let active = task.attempts.iter().rev().find(|item| {
                    Some(item.attempt_id.as_str()) == task.active_attempt_id.as_deref()
                        || item.failure.as_deref() == Some(LEGACY_RESTARTED)
                });
                let session = active
                    .and_then(|attempt| attempt.session_ref.as_deref())
                    .or_else(|| {
                        let [only] = task.sessions.as_slice() else {
                            return None;
                        };
                        Some(only.task_session_id.as_str())
                    });
                // The agent may already have committed this session's exit.
                if !session
                    .and_then(|id| sessions.get(id))
                    .and_then(|session| session.worker.as_ref())
                    .is_some_and(|worker| worker.exit.is_some())
                {
                    targets.push(target(session, None));
                }
            }
            for item in &mut targets[start..] {
                if let Some(session) = item.session_id.as_deref().and_then(|id| sessions.get(id)) {
                    item.identity.clone_from(&session.launch_identity);
                    item.guarded = session.worker.as_ref().is_some_and(|worker| worker.guarded);
                }
            }
        }
        targets
    }

    /// Apply process observations under the task-store lease. Calling again
    /// with the same evidence leaves both the document and its mtime intact.
    pub fn reconcile_worker_recovery(
        &mut self,
        observations: &[(WorkerRecoveryTarget, WorkerRecoveryEvidence)],
        timestamp: &str,
        startup: bool,
        before_migration: impl FnOnce() -> Result<(), String>,
    ) -> Result<usize, TaskStoreError> {
        const OPERATION: &str = "reconcile worker recovery in";
        if self
            .document
            .worker_recovery_version
            .is_some_and(|version| version != MIGRATION)
        {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                "unsupported worker recovery version",
            ));
        }
        let migrate = self.needs_worker_recovery_migration();
        let mut queue_flags = Vec::new();
        let mut other_interrupted = Vec::new();
        if startup {
            let tasks = self
                .tasks()
                .iter()
                .map(|task| (task.task_id.as_str(), task))
                .collect::<HashMap<_, _>>();
            for (index, delegation) in self.delegations().iter().enumerate() {
                match &delegation.child {
                    DelegationChild::TaskSession {
                        task_id,
                        task_session_id,
                        ..
                    } => {
                        if let Some(task) = tasks.get(task_id.as_str()) {
                            if task_session_id.is_none()
                                && delegation.worker_recovery_required
                                && delegation.status == DelegationStatus::Requested
                                && verified_unstarted_queue(task)
                            {
                                queue_flags.push(index);
                            }
                        } else if delegation.status.is_active() {
                            other_interrupted.push(index);
                        }
                    }
                    _ if delegation.status.is_active() => other_interrupted.push(index),
                    _ => (),
                }
            }
        }
        let changes = observations
            .iter()
            .filter_map(|(target, evidence)| {
                let task = target.check_task(self)?;
                let session = target.session_id.as_deref().and_then(|id| {
                    task.sessions
                        .iter()
                        .find(|session| session.task_session_id == id)
                });
                if session.and_then(|session| session.launch_identity.as_ref())
                    != target.identity.as_ref()
                    || session
                        .and_then(|session| session.worker.as_ref())
                        .is_some_and(|worker| worker.exit.is_some())
                {
                    return None;
                }
                let prior = task
                    .worker_recovery_fences
                    .iter()
                    .find(|fence| same_fence(fence, target));
                if prior.is_none()
                    && task
                        .worker_folder_releases
                        .iter()
                        .any(|release| same_fence(&release.fence, target))
                {
                    return None;
                }
                if let WorkerRecoveryEvidence::Fenced(reason) = evidence {
                    if prior.is_some_and(|prior| prior.reason == *reason) {
                        return None;
                    }
                }
                let task_index = if self
                    .tasks()
                    .get(target.task_index)
                    .is_some_and(|row| row.task_id == target.task_id)
                {
                    target.task_index
                } else {
                    self.tasks()
                        .iter()
                        .position(|row| row.task_id == target.task_id)?
                };
                Some((task_index, target, evidence))
            })
            .collect::<Vec<_>>();
        if changes.is_empty() && !migrate && queue_flags.is_empty() && other_interrupted.is_empty()
        {
            return Ok(0);
        }

        let mut candidate = self.document.clone();
        let delegate_indices = candidate
            .delegations
            .iter()
            .enumerate()
            .map(|(position, d)| (d.delegation_id.clone(), position))
            .collect::<HashMap<_, _>>();
        if migrate {
            candidate.worker_recovery_version = Some(MIGRATION);
        }
        for index in queue_flags {
            let delegation = &mut candidate.delegations[index];
            delegation.worker_recovery_required = false;
            delegation.updated_at = timestamp.to_string();
        }
        for index in other_interrupted {
            let delegation = &mut candidate.delegations[index];
            delegation.status = DelegationStatus::Interrupted;
            delegation.updated_at = timestamp.to_string();
        }
        for (index, target, evidence) in changes.iter().copied() {
            let task = &mut candidate.tasks[index];
            let delegation = target
                .delegation_id
                .as_ref()
                .and_then(|id| delegate_indices.get(id))
                .map(|&index| &mut candidate.delegations[index]);
            match evidence {
                WorkerRecoveryEvidence::Fenced(reason) => {
                    let fence = target.fence(*reason);
                    if let Some(existing) = task
                        .worker_recovery_fences
                        .iter_mut()
                        .find(|fence| same_fence(fence, target))
                    {
                        *existing = fence;
                    } else {
                        task.worker_recovery_fences.push(fence);
                    }
                    if let Some(delegation) = delegation {
                        if !delegation.worker_recovery_required {
                            delegation.worker_recovery_required = true;
                            delegation.updated_at = timestamp.to_string();
                        }
                    }
                }
                WorkerRecoveryEvidence::Drained(disposition) => {
                    task.worker_recovery_fences
                        .retain(|fence| !same_fence(fence, target));
                    let reason = match disposition {
                        WorkerExitDisposition::Exited => "Worker exited before reporting",
                        WorkerExitDisposition::Stopped => "Worker stopped before reporting",
                        WorkerExitDisposition::TimedOut => "Worker stopped at its time limit",
                        WorkerExitDisposition::Interrupted => RESTARTED,
                    };
                    resolve_worker(
                        task,
                        target.session_id.as_deref(),
                        delegation,
                        *disposition,
                        timestamp,
                        reason,
                    );
                }
            }
        }

        if migrate {
            before_migration()
                .map_err(|detail| TaskStoreError::new(OPERATION, &self.path, detail))?;
        }
        self.commit_candidate(candidate)?;
        Ok(changes.len())
    }
}

fn same_fence(fence: &WorkerRecoveryFence, target: &WorkerRecoveryTarget) -> bool {
    fence.session_id == target.session_id && fence.delegation_id == target.delegation_id
}

fn verified_unstarted_queue(task: &TaskRecord) -> bool {
    task.lifecycle == TaskLifecycle::Queued
        && task.active_attempt_id.as_ref().is_some_and(|id| {
            task.attempts.iter().any(|attempt| {
                &attempt.attempt_id == id
                    && attempt.state == AttemptState::Queued
                    && attempt.executor == ExecutorTarget::Local
                    && attempt.session_ref.is_none()
            })
        })
}

fn resolve_worker(
    task: &mut TaskRecord,
    session_id: Option<&str>,
    delegation: Option<&mut Delegation>,
    disposition: WorkerExitDisposition,
    timestamp: &str,
    reason: &str,
) {
    let mut final_status = None;
    if let Some(session) = task
        .sessions
        .iter_mut()
        .find(|session| Some(session.task_session_id.as_str()) == session_id)
    {
        let worker = session.worker.get_or_insert_with(Default::default);
        worker.exit = Some(disposition);
        final_status = worker.report.as_ref().map(|report| report.status);
        session.updated_at = timestamp.to_string();
    }
    if let Some(delegation) = delegation {
        if delegation.result.is_some() {
            final_status = match delegation.status {
                DelegationStatus::Completed => Some(WorkerReportStatus::Done),
                DelegationStatus::Blocked => Some(WorkerReportStatus::Blocked),
                _ => final_status,
            };
        } else if delegation.status.is_active()
            || delegation.status == DelegationStatus::Interrupted
        {
            delegation.status = if disposition == WorkerExitDisposition::Interrupted {
                DelegationStatus::Interrupted
            } else {
                DelegationStatus::Failed {
                    message: reason.to_string(),
                }
            };
            delegation.result = Some(crate::delegations::worker_result(TaskHandoff {
                summary: reason.to_string(),
                decisions: Vec::new(),
                next_steps: Vec::new(),
                blockers: Vec::new(),
                updated_by_session_id: session_id.map(str::to_owned),
                updated_at: timestamp.to_string(),
            }));
            delegation.updated_at = timestamp.to_string();
        }
        delegation.worker_recovery_required = false;
    }
    let lifecycle = match final_status {
        Some(WorkerReportStatus::Done) => TaskLifecycle::Completed,
        Some(WorkerReportStatus::Blocked) => TaskLifecycle::WaitingForInput,
        None if disposition == WorkerExitDisposition::Interrupted => TaskLifecycle::Interrupted,
        None => TaskLifecycle::Stopped,
    };
    let active_matches = task.attempts.iter().any(|attempt| {
        Some(attempt.attempt_id.as_str()) == task.active_attempt_id.as_deref()
            && attempt
                .session_ref
                .as_deref()
                .is_none_or(|id| Some(id) == session_id)
    });
    // Terminal records may describe a later or independent historical
    // outcome. Retain them, including any accepted worker report.
    if task.lifecycle.is_active() && (active_matches || task.active_attempt_id.is_none()) {
        task.lifecycle = lifecycle;
        task.last_error = (lifecycle == TaskLifecycle::Interrupted).then(|| reason.to_string());
        if lifecycle == TaskLifecycle::Interrupted {
            task.attention =
                TaskAttention::raised(TaskAttentionReason::Interrupted, &task.attention, timestamp);
        }
        if let Some(index) = task.active_attempt_id.as_ref().and_then(|id| {
            task.attempts
                .iter()
                .position(|attempt| &attempt.attempt_id == id)
        }) {
            let attempt = &mut task.attempts[index];
            attempt.state =
                AttemptState::for_lifecycle(lifecycle).expect("recovered worker lifecycle");
            if !attempt.state.is_active() {
                attempt.ended_at = Some(timestamp.to_string());
                attempt.failure.clone_from(&task.last_error);
                task.active_attempt_id = None;
            }
        }
        task.updated_at = timestamp.into();
    }
}

#[cfg(test)]
#[path = "worker_recovery_tests.rs"]
mod tests;
