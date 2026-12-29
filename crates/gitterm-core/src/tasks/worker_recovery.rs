use super::*;
use chrono::{DateTime, TimeDelta, Utc};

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
    pub tracks_groups: bool,
    pub checkout: Option<PathBuf>,
    // An otherwise settled session needs a fence only when drain is unproven.
    fence_if_unproven: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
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

    fn matches_task(&self, task: &TaskRecord) -> bool {
        let session = self.session_id.as_deref().and_then(|id| {
            task.sessions
                .iter()
                .find(|session| session.task_session_id == id)
        });
        let worker = session.and_then(|session| session.worker.as_ref());
        task.worktree.path == self.checkout
            && session.and_then(|session| session.launch_identity.as_ref())
                == self.identity.as_ref()
            && worker.is_some_and(|worker| worker.guarded) == self.guarded
            && worker.is_some_and(|worker| worker.tracks_groups) == self.tracks_groups
            && !worker.is_some_and(|worker| worker.exit.is_some())
            && !task
                .worker_folder_releases
                .iter()
                .any(|release| same_fence(&release.fence, self))
    }
}

impl TaskStore {
    pub fn worker_recovery_is_current(&self, target: &WorkerRecoveryTarget) -> bool {
        target
            .check_task(self)
            .is_some_and(|task| target.matches_task(task))
    }

    pub fn worker_recovery_exit_recorded(&self, target: &WorkerRecoveryTarget) -> bool {
        let Some(session_id) = target.session_id.as_deref() else {
            return false;
        };
        target.check_task(self).is_some_and(|task| {
            task.sessions.iter().any(|session| {
                session.task_session_id == session_id
                    && session.launch_identity == target.identity
                    && session
                        .worker
                        .as_ref()
                        .is_some_and(|worker| worker.exit.is_some())
            })
        })
    }

    pub fn worker_recovery_target_for_fence(
        &self,
        task_id: &str,
        fence: &WorkerRecoveryFence,
    ) -> Option<WorkerRecoveryTarget> {
        let task_index = self
            .tasks()
            .iter()
            .position(|task| task.task_id == task_id)?;
        let task = &self.tasks()[task_index];
        if !task.worker_recovery_fences.contains(fence) {
            return None;
        }
        let session = fence.session_id.as_deref().and_then(|id| {
            task.sessions
                .iter()
                .find(|session| session.task_session_id == id)
        });
        let worker = session.and_then(|session| session.worker.as_ref());
        Some(WorkerRecoveryTarget {
            task_id: task_id.into(),
            task_index,
            session_id: fence.session_id.clone(),
            delegation_id: fence.delegation_id.clone(),
            identity: session.and_then(|session| session.launch_identity.clone()),
            guarded: worker.is_some_and(|worker| worker.guarded),
            tracks_groups: worker.is_some_and(|worker| worker.tracks_groups),
            checkout: task.worktree.path.clone(),
            fence_if_unproven: false,
        })
    }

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
            tracks_groups: session
                .worker
                .as_ref()
                .is_some_and(|worker| worker.tracks_groups),
            checkout: task.worktree.path.clone(),
            fence_if_unproven: false,
        })
    }

    /// A single startup scan. Keep only the rows that need process evidence.
    pub fn worker_recovery_targets(&self) -> Vec<WorkerRecoveryTarget> {
        let legacy = self.needs_worker_recovery_migration();
        let mut delegates = HashMap::<&str, Vec<&Delegation>>::new();
        for d in self.delegations() {
            if let DelegationChild::TaskSession {
                task_id,
                task_session_id,
                ..
            } = &d.child
            {
                if task_session_id.is_some() || d.status.is_active() || d.worker_recovery_required {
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
            let mut by_session = HashMap::<Option<&str>, usize>::new();
            let active = task.attempts.iter().rev().find(|attempt| {
                Some(attempt.attempt_id.as_str()) == task.active_attempt_id.as_deref()
            });
            let report_matches_active = |session: Option<&str>| {
                matches!(
                    task.lifecycle,
                    TaskLifecycle::Running | TaskLifecycle::WaitingForInput
                ) && active
                    .and_then(|attempt| attempt.session_ref.as_deref())
                    .map_or(task.sessions.len() == 1, |id| Some(id) == session)
            };
            let target =
                |session_id: Option<&str>, delegation_id: Option<&str>| WorkerRecoveryTarget {
                    task_id: task.task_id.clone(),
                    task_index,
                    session_id: session_id.map(str::to_owned),
                    delegation_id: delegation_id.map(str::to_owned),
                    identity: None,
                    guarded: false,
                    tracks_groups: false,
                    checkout: task.worktree.path.clone(),
                    fence_if_unproven: false,
                };

            for session in &task.sessions {
                sessions.insert(session.task_session_id.as_str(), session);
                if session
                    .worker
                    .as_ref()
                    .is_some_and(|worker| worker.guarded && worker.exit.is_none())
                {
                    by_session.insert(Some(&session.task_session_id), targets.len());
                    targets.push(target(Some(&session.task_session_id), None));
                }
            }
            for fence in &task.worker_recovery_fences {
                let session = fence.session_id.as_deref();
                if let Some(&index) = by_session.get(&session) {
                    targets[index]
                        .delegation_id
                        .clone_from(&fence.delegation_id);
                } else {
                    by_session.insert(session, targets.len());
                    targets.push(target(session, fence.delegation_id.as_deref()));
                }
            }
            if let Some(delegations) = delegates.get(task.task_id.as_str()) {
                for delegation in delegations.iter().rev() {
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
                    let session = task_session_id.as_deref();
                    if let Some(&index) = by_session.get(&session) {
                        if targets[index].delegation_id.is_none() {
                            targets[index].delegation_id = Some(delegation.delegation_id.clone());
                        }
                    } else if (legacy && delegation.status.is_active())
                        || delegation.worker_recovery_required
                    {
                        by_session.insert(session, targets.len());
                        targets.push(target(session, Some(&delegation.delegation_id)));
                    } else if legacy
                        && matches!(
                            delegation.status,
                            DelegationStatus::Completed | DelegationStatus::Blocked
                        )
                        && delegation.has_result()
                        && session
                            .and_then(|id| sessions.get(id))
                            .is_some_and(|session| session.launch_identity.is_some())
                    {
                        let mut reported = target(session, Some(&delegation.delegation_id));
                        reported.fence_if_unproven = !report_matches_active(session);
                        by_session.insert(session, targets.len());
                        targets.push(reported);
                    }
                }
            }
            if legacy
                && !targets[start..].iter().any(|item| !item.fence_if_unproven)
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
                if !by_session.contains_key(&session)
                    && !session
                        .and_then(|id| sessions.get(id))
                        .and_then(|session| session.worker.as_ref())
                        .is_some_and(|worker| worker.exit.is_some())
                {
                    by_session.insert(session, targets.len());
                    targets.push(target(session, None));
                }
            }
            if legacy
                && matches!(
                    task.lifecycle,
                    TaskLifecycle::Completed | TaskLifecycle::WaitingForInput
                )
            {
                let reported = task
                    .handoff
                    .as_ref()
                    .and_then(|handoff| handoff.updated_by_session_id.as_deref());
                if let Some(id) = reported.filter(|id| {
                    sessions
                        .get(id)
                        .is_some_and(|session| session.launch_identity.is_some())
                        && !by_session.contains_key(&Some(*id))
                }) {
                    let mut reported = target(Some(id), None);
                    reported.fence_if_unproven = !report_matches_active(Some(id));
                    by_session.insert(Some(id), targets.len());
                    targets.push(reported);
                }
            }
            let released: HashSet<_> = task
                .worker_folder_releases
                .iter()
                .filter_map(|release| release.fence.session_id.as_deref())
                .collect();
            for session in &task.sessions {
                let id = session.task_session_id.as_str();
                if session.launch_identity.is_some()
                    && session
                        .worker
                        .as_ref()
                        .is_none_or(|worker| worker.exit.is_none())
                    && !by_session.contains_key(&Some(id))
                    && !released.contains(id)
                {
                    let mut saved = target(Some(id), None);
                    saved.fence_if_unproven = true;
                    targets.push(saved);
                }
            }
            for item in &mut targets[start..] {
                if let Some(session) = item.session_id.as_deref().and_then(|id| sessions.get(id)) {
                    item.identity.clone_from(&session.launch_identity);
                    item.guarded = session.worker.as_ref().is_some_and(|worker| worker.guarded);
                    item.tracks_groups = session
                        .worker
                        .as_ref()
                        .is_some_and(|worker| worker.tracks_groups);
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
        boot_time: Option<DateTime<Utc>>,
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
        let pre_boot = boot_time
            .filter(|boot| {
                startup
                    && timestamp
                        .parse::<DateTime<Utc>>()
                        .is_ok_and(|now| *boot <= now)
            })
            .and_then(|boot| {
                let cutoff = boot.checked_sub_signed(TimeDelta::minutes(5))?;
                Some((cutoff, boot.to_rfc3339()))
            });
        let mut delegation_starts = HashMap::new();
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
                            if pre_boot.is_some() {
                                delegation_starts
                                    .insert(delegation.delegation_id.as_str(), delegation);
                            }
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
                if !target.matches_task(task) {
                    return None;
                }
                let prior = task
                    .worker_recovery_fences
                    .iter()
                    .find(|fence| same_fence(fence, target));
                // Checkout inspection has already run. Its fence (including
                // an inspection error) takes precedence over boot evidence.
                let boot_stamp = match (evidence, &pre_boot) {
                    (WorkerRecoveryEvidence::Fenced(reason), Some((cutoff, stamp)))
                        if missing_worker(reason)
                            && prior.is_none_or(|fence| missing_worker(&fence.reason))
                            && worker_activity_predates_boot(
                                task,
                                target,
                                &delegation_starts,
                                *cutoff,
                            ) =>
                    {
                        Some(stamp.as_str())
                    }
                    _ => None,
                };
                if prior.is_none()
                    && target.fence_if_unproven
                    && (boot_stamp.is_some()
                        || matches!(evidence, WorkerRecoveryEvidence::Drained(_)))
                {
                    return None;
                }
                if let WorkerRecoveryEvidence::Fenced(reason) = evidence {
                    if boot_stamp.is_none()
                        && prior.is_some_and(|prior| prior.reason.same_observation(reason))
                    {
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
                Some((task_index, target, evidence, boot_stamp))
            })
            .collect::<Vec<_>>();
        if changes.is_empty() && !migrate && queue_flags.is_empty() && other_interrupted.is_empty()
        {
            return Ok(0);
        }

        let mut candidate = self.document.as_ref().clone();
        let delegate_indices = candidate
            .delegations
            .iter()
            .enumerate()
            .map(|(position, d)| (d.delegation_id.clone(), position))
            .collect::<HashMap<_, _>>();
        if migrate {
            candidate.worker_recovery_version = Some(MIGRATION);
        }
        let mut changed_delegations = Vec::new();
        for index in queue_flags {
            changed_delegations.push(index);
            let delegation = &mut candidate.delegations[index];
            delegation.worker_recovery_required = false;
            delegation.updated_at = timestamp.to_string();
        }
        for index in other_interrupted {
            changed_delegations.push(index);
            let delegation = &mut candidate.delegations[index];
            delegation.status = DelegationStatus::Interrupted;
            delegation.updated_at = timestamp.to_string();
        }
        for (index, target, evidence, boot_stamp) in changes.iter().copied() {
            let task = &mut candidate.tasks[index];
            let delegation = target
                .delegation_id
                .as_ref()
                .and_then(|id| delegate_indices.get(id))
                .map(|&index| {
                    changed_delegations.push(index);
                    &mut candidate.delegations[index]
                });
            let (resolution, stamp) = match (boot_stamp, evidence) {
                (Some(stamp), _) => (WorkerResolution::Boot, stamp),
                (None, WorkerRecoveryEvidence::Drained(disposition)) => {
                    (WorkerResolution::Drained(*disposition), timestamp)
                }
                (None, WorkerRecoveryEvidence::Fenced(reason)) => {
                    let fence = target.fence(reason.clone());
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
                        // A live worker still ends its own turn.
                        if *reason != WorkerRecoveryReason::LiveWorker
                            && delegation.result.is_none()
                            && delegation.status.is_active()
                            && target.session_id.as_deref().is_some_and(|id| {
                                task.sessions.iter().any(|session| {
                                    session.task_session_id == id
                                        && session
                                            .worker
                                            .as_ref()
                                            .and_then(|worker| worker.acp_completion.as_ref())
                                            .is_some_and(|completion| {
                                                completion.report.is_some()
                                                    && completion.end.is_none()
                                            })
                                })
                            })
                        {
                            let disposition = if startup {
                                WorkerExitDisposition::Interrupted
                            } else {
                                WorkerExitDisposition::GuardFailed
                            };
                            resolve_worker(
                                task,
                                target.session_id.as_deref(),
                                Some(delegation),
                                WorkerResolution::Unverified(disposition),
                                timestamp,
                            );
                        }
                    }
                    continue;
                }
            };
            task.worker_recovery_fences
                .retain(|fence| !same_fence(fence, target));
            resolve_worker(
                task,
                target.session_id.as_deref(),
                delegation,
                resolution,
                stamp,
            );
        }

        if migrate {
            before_migration()
                .map_err(|detail| TaskStoreError::new(OPERATION, &self.path, detail))?;
        }
        let tasks: Vec<_> = changes.iter().map(|(index, _, _, _)| *index).collect();
        self.commit_candidate(candidate, &tasks, &changed_delegations)?;
        Ok(changes.len())
    }
}

fn missing_worker(reason: &WorkerRecoveryReason) -> bool {
    matches!(
        reason,
        WorkerRecoveryReason::MissingIdentity | WorkerRecoveryReason::MissingSession
    )
}

fn worker_activity_predates_boot(
    task: &TaskRecord,
    target: &WorkerRecoveryTarget,
    delegations: &HashMap<&str, &Delegation>,
    cutoff: DateTime<Utc>,
) -> bool {
    if matches!(
        task.lifecycle,
        TaskLifecycle::Draft | TaskLifecycle::Preparing | TaskLifecycle::Queued
    ) {
        return false;
    }
    let before_cutoff = |stamp: &str| {
        stamp
            .parse::<DateTime<Utc>>()
            .is_ok_and(|time| time <= cutoff)
    };
    // An attempt with no recorded end can belong to a chat reopened since boot.
    let Some(attempt) = task.attempts.last().filter(|attempt| {
        !matches!(
            attempt.state,
            AttemptState::Preparing | AttemptState::Queued
        ) && before_cutoff(&attempt.started_at)
            && attempt.ended_at.as_deref().is_some_and(before_cutoff)
    }) else {
        return false;
    };
    let session_id = target
        .session_id
        .as_deref()
        .or(attempt.session_ref.as_deref());
    if session_id.is_some_and(|id| {
        !task
            .sessions
            .iter()
            .any(|session| session.task_session_id == id && before_cutoff(&session.created_at))
    }) {
        return false;
    }
    target.delegation_id.as_deref().is_none_or(|id| {
        delegations.get(id).is_some_and(|delegation| {
            matches!(&delegation.child, DelegationChild::TaskSession { task_id, task_session_id, .. }
                if task_id == &task.task_id && task_session_id == &target.session_id)
                && before_cutoff(&delegation.created_at)
        })
    })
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

fn worker_exit_reason(disposition: Option<WorkerExitDisposition>) -> &'static str {
    match disposition {
        Some(WorkerExitDisposition::Exited) => "Worker exited before reporting",
        Some(WorkerExitDisposition::Stopped) => "Worker stopped before reporting",
        Some(WorkerExitDisposition::TimedOut) => "Worker stopped at its time limit",
        Some(WorkerExitDisposition::Interrupted) => RESTARTED,
        Some(WorkerExitDisposition::LaunchFailed) => "Worker provider failed to launch",
        Some(WorkerExitDisposition::GuardFailed) => {
            "Worker guard failed before the worker reported"
        }
        Some(WorkerExitDisposition::DrainFailed) => {
            "Worker guard could not drain the worker session"
        }
        None => "Folder released by local owner attestation",
    }
}

fn handoff_report(task: &TaskRecord, session_id: Option<&str>) -> Option<WorkerReportStatus> {
    task.handoff
        .as_ref()
        .filter(|handoff| {
            session_id.is_some() && handoff.updated_by_session_id.as_deref() == session_id
        })
        .and(match task.lifecycle {
            TaskLifecycle::Completed => Some(WorkerReportStatus::Done),
            TaskLifecycle::WaitingForInput => Some(WorkerReportStatus::Blocked),
            _ => None,
        })
}

fn acp_session_end_note(
    disposition: Option<WorkerExitDisposition>,
    end: Option<&AcpWorkerTurnEnd>,
) -> Option<&'static str> {
    use crate::chat::types::TurnStatus;

    match (disposition, end.map(|end| &end.status)) {
        (Some(WorkerExitDisposition::TimedOut), Some(_)) => {
            Some("The worker session reached its three-minute finishing deadline.")
        }
        (Some(WorkerExitDisposition::TimedOut), None) => {
            Some("The worker session reached its time limit.")
        }
        (_, Some(TurnStatus::Failed(_))) => Some("The Antigravity turn ended with an error."),
        (_, Some(TurnStatus::Interrupted)) => Some("The Antigravity turn was cancelled."),
        (Some(WorkerExitDisposition::Interrupted), _) => {
            Some("The agent restarted before the worker session closed.")
        }
        (Some(WorkerExitDisposition::Exited), Some(TurnStatus::Completed)) => None,
        (Some(WorkerExitDisposition::Exited), _) => {
            Some("The Antigravity adapter exited before confirming the turn ended.")
        }
        (Some(WorkerExitDisposition::Stopped), _) => Some("The worker session was stopped."),
        _ => Some("The worker session ended after a process or guard failure."),
    }
}

pub(super) enum WorkerResolution {
    Drained(WorkerExitDisposition),
    Unverified(WorkerExitDisposition),
    /// The computer restarted since the worker ended. Nothing is delivered.
    Boot,
    OwnerAttested,
}

pub(super) fn resolve_worker(
    task: &mut TaskRecord,
    session_id: Option<&str>,
    delegation: Option<&mut Delegation>,
    resolution: WorkerResolution,
    timestamp: &str,
) {
    use crate::chat::types::TurnStatus;

    let unverified = matches!(resolution, WorkerResolution::Unverified(_));
    let boot_release = matches!(resolution, WorkerResolution::Boot);
    let disposition = match resolution {
        WorkerResolution::Drained(disposition) | WorkerResolution::Unverified(disposition) => {
            Some(disposition)
        }
        WorkerResolution::Boot => Some(WorkerExitDisposition::Interrupted),
        WorkerResolution::OwnerAttested => None,
    };
    let disposition = if !boot_release
        && matches!(
            disposition,
            Some(
                WorkerExitDisposition::Exited
                    | WorkerExitDisposition::Stopped
                    | WorkerExitDisposition::Interrupted
            )
        )
        && delegation
            .as_ref()
            .is_some_and(|row| row.time_limit_reached_at.is_some())
    {
        Some(WorkerExitDisposition::TimedOut)
    } else {
        disposition
    };
    let mut final_status = handoff_report(task, session_id);
    let mut resolving_guard = false;
    let mut acp_end = None;
    let mut acp_handoff = None;
    let can_publish_acp = !boot_release
        && disposition.is_some()
        && delegation.as_ref().is_some_and(|row| {
            row.result.is_none()
                && (row.status.is_active() || row.status == DelegationStatus::Interrupted)
        });
    let acp_already_published = delegation
        .as_ref()
        .is_some_and(|row| row.result.is_some() && row.worker_recovery_required);
    if let Some(session) = task
        .sessions
        .iter_mut()
        .find(|session| Some(session.task_session_id.as_str()) == session_id)
    {
        let worker = session.worker.get_or_insert_with(Default::default);
        resolving_guard = worker.guarded;
        if let Some(disposition) = disposition.filter(|_| !unverified) {
            worker.exit = Some(disposition);
        }
        let completion = if unverified {
            worker.acp_completion.clone()
        } else {
            worker.acp_completion.take()
        };
        if let Some(completion) = completion.filter(|_| can_publish_acp || acp_already_published) {
            acp_end = completion.end;
            if let Some(mut report) = completion.report.filter(|_| can_publish_acp) {
                if let Some(note) = acp_session_end_note(disposition, acp_end.as_ref()) {
                    report.handoff.summary = format!("{note}\n\n{}", report.handoff.summary);
                }
                acp_handoff = Some(report.handoff.clone());
                worker.report = Some(report);
            }
        }
        final_status = worker
            .report
            .as_ref()
            .map(|report| report.status)
            .or(final_status);
        if !boot_release {
            session.updated_at = timestamp.to_string();
        }
    }
    let (reason, acp_lifecycle) = match acp_end.as_ref().map(|end| &end.status) {
        Some(TurnStatus::Failed(message)) if !message.trim().is_empty() => {
            (message.as_str(), Some(TaskLifecycle::Failed))
        }
        Some(TurnStatus::Failed(_)) => ("Antigravity turn failed", Some(TaskLifecycle::Failed)),
        Some(TurnStatus::Interrupted) => (
            "Antigravity turn cancelled",
            Some(TaskLifecycle::Interrupted),
        ),
        Some(TurnStatus::Completed) => (
            worker_exit_reason(Some(WorkerExitDisposition::Exited)),
            Some(TaskLifecycle::Stopped),
        ),
        None => (worker_exit_reason(disposition), None),
    };
    let unreported_summary = acp_end
        .as_ref()
        .filter(|end| end.status == TurnStatus::Completed)
        .map(|end| end.last_message.trim())
        .filter(|summary| !summary.is_empty());
    if let Some(delegation) = delegation {
        // Boot proves the worker is gone without supplying a report to deliver.
        if boot_release && delegation.status.is_active() {
            delegation.status = DelegationStatus::Interrupted;
        }
        if delegation.result.is_some() {
            final_status = match delegation.status {
                DelegationStatus::Completed => Some(WorkerReportStatus::Done),
                DelegationStatus::Blocked => Some(WorkerReportStatus::Blocked),
                _ => final_status,
            };
        } else if !boot_release
            && (delegation.status.is_active() || delegation.status == DelegationStatus::Interrupted)
        {
            delegation.status = match (&acp_handoff, final_status, acp_lifecycle) {
                (Some(_), Some(WorkerReportStatus::Done), _) => DelegationStatus::Completed,
                (Some(_), Some(WorkerReportStatus::Blocked), _) => DelegationStatus::Blocked,
                (_, _, Some(TaskLifecycle::Interrupted)) => DelegationStatus::Interrupted,
                (_, _, None)
                    if matches!(disposition, Some(WorkerExitDisposition::Interrupted) | None) =>
                {
                    DelegationStatus::Interrupted
                }
                _ => DelegationStatus::Failed {
                    // Failed deliveries render their status message. Include
                    // the fallback summary in the requesting chat's result.
                    message: unreported_summary.map_or_else(
                        || reason.to_string(),
                        |summary| format!("{reason}\n\n{summary}"),
                    ),
                },
            };
            let acp_outcome = acp_handoff.is_some() || acp_end.is_some();
            let handoff = acp_handoff.unwrap_or_else(|| TaskHandoff {
                summary: unreported_summary.unwrap_or(reason).to_string(),
                decisions: Vec::new(),
                next_steps: Vec::new(),
                blockers: Vec::new(),
                updated_by_session_id: session_id.map(str::to_owned),
                updated_at: timestamp.to_string(),
            });
            if acp_outcome {
                task.handoff = Some(handoff.clone());
            }
            delegation.result = Some(crate::delegations::worker_result(handoff));
            delegation.updated_at = timestamp.to_string();
        }
        delegation.worker_recovery_required = unverified;
    }
    if unverified {
        // The chat can receive the result while the existing guard or
        // recovery fence still owns the checkout.
        task.updated_at = timestamp.to_string();
        return;
    }
    let released = |id| {
        task.worker_folder_releases
            .iter()
            .any(|release| release.fence.session_id.as_deref() == Some(id))
    };
    let another_guard_live = task.sessions.iter().any(|session| {
        let id = session.task_session_id.as_str();
        Some(id) != session_id
            && session
                .worker
                .as_ref()
                .is_some_and(|worker| worker.guarded && worker.exit.is_none())
            && !released(id)
    });
    if !task.lifecycle.is_active() || another_guard_live {
        return;
    }
    let active_index = task.active_attempt_id.as_ref().and_then(|id| {
        task.attempts
            .iter()
            .position(|attempt| &attempt.attempt_id == id)
    });
    if task.active_attempt_id.is_some() && active_index.is_none() {
        return;
    }
    let other_owner = active_index
        .and_then(|index| task.attempts[index].session_ref.as_deref())
        .filter(|id| Some(*id) != session_id);
    // The last guard releases the checkout. The attempt owner's durable
    // outcome determines how the task settles, even after a restart.
    let (disposition, final_status, acp_lifecycle, reason) = if let Some(owner) = other_owner {
        let Some(worker) = task
            .sessions
            .iter()
            .find(|session| session.task_session_id == owner)
            .and_then(|session| session.worker.as_ref())
            .filter(|worker| {
                resolving_guard && worker.guarded && (worker.exit.is_some() || released(owner))
            })
        else {
            return;
        };
        (
            worker.exit,
            worker
                .report
                .as_ref()
                .map(|report| report.status)
                .or_else(|| handoff_report(task, Some(owner))),
            None,
            worker_exit_reason(worker.exit),
        )
    } else {
        (disposition, final_status, acp_lifecycle, reason)
    };
    let lifecycle = match (final_status, disposition) {
        (Some(WorkerReportStatus::Done), _) => TaskLifecycle::Completed,
        (Some(WorkerReportStatus::Blocked), _) if boot_release => TaskLifecycle::Interrupted,
        (Some(WorkerReportStatus::Blocked), _) => TaskLifecycle::WaitingForInput,
        (None, _) if acp_lifecycle.is_some() => acp_lifecycle.unwrap(),
        (None, Some(WorkerExitDisposition::Interrupted) | None) => TaskLifecycle::Interrupted,
        (
            None,
            Some(
                WorkerExitDisposition::LaunchFailed
                | WorkerExitDisposition::GuardFailed
                | WorkerExitDisposition::DrainFailed,
            ),
        ) => TaskLifecycle::Failed,
        (None, _) => TaskLifecycle::Stopped,
    };
    task.lifecycle = lifecycle;
    task.last_error = matches!(
        lifecycle,
        TaskLifecycle::Failed | TaskLifecycle::Interrupted
    )
    .then(|| reason.to_string());
    if let Some(attention) = match lifecycle {
        TaskLifecycle::Interrupted if !boot_release => Some(TaskAttentionReason::Interrupted),
        TaskLifecycle::Failed if !boot_release => Some(TaskAttentionReason::ExecutionFailed),
        _ => None,
    } {
        task.attention = TaskAttention::raised(attention, &task.attention, timestamp);
    }
    if let Some(index) = active_index {
        let attempt = &mut task.attempts[index];
        if attempt.session_ref.is_none() {
            attempt.session_ref = session_id.map(str::to_owned);
        }
        attempt.state = AttemptState::for_lifecycle(lifecycle).expect("recovered worker lifecycle");
        if !attempt.state.is_active() {
            attempt.ended_at = Some(timestamp.to_string());
            attempt.failure.clone_from(&task.last_error);
            task.active_attempt_id = None;
        }
    }
    if !boot_release {
        task.updated_at = timestamp.into();
    }
}

impl TaskStore {
    /// The host checks the local-owner boundary and live worker observations
    /// before attesting. This commit clears exactly the reviewed reservation.
    #[cfg(any(feature = "agent-host", test))]
    pub fn attest_worker_folder(
        &mut self,
        task_id: &str,
        folder: &Path,
        expected_updated_at: &str,
        expected: &WorkerRecoveryFence,
        actor: &str,
        timestamp: &str,
    ) -> Result<bool, TaskStoreError> {
        const OPERATION: &str = "attest worker checkout in";
        let error = |detail| TaskStoreError::new(OPERATION, &self.path, detail);
        let task = self
            .get(task_id)
            .ok_or_else(|| error(format!("task {task_id} does not exist")))?;
        if task.executor != ExecutorTarget::Local
            || !matches!(
                task.workspace.location,
                WorkspaceLocationIdentity::Local { .. }
            )
            || task.worktree.path.as_deref() != Some(folder)
        {
            return Err(error(format!(
                "task {task_id} no longer has the expected local checkout"
            )));
        }
        if task.worker_folder_releases.iter().any(|release| {
            release.folder == folder
                && release.fence == *expected
                && release.task_updated_at == expected_updated_at
        }) {
            return Ok(false);
        }
        if task.updated_at != expected_updated_at || !task.worker_recovery_fences.contains(expected)
        {
            return Err(error(format!(
                "task {task_id}'s worker recovery changed; open it again"
            )));
        }
        if !expected.reason.owner_release_allowed()
            || verified_unstarted_queue(task)
            || task
                .worker_recovery_fences
                .iter()
                .any(|fence| fence.reason == WorkerRecoveryReason::LiveWorker)
        {
            return Err(error(format!(
                "task {task_id} still has an active or queued launch"
            )));
        }
        if !matches!(
            expected.reason,
            WorkerRecoveryReason::InspectionUnavailable
                | WorkerRecoveryReason::TrackedGroupsLive
                | WorkerRecoveryReason::CheckoutInUse { .. }
        ) && expected.session_id.as_ref().is_some_and(|id| {
            task.sessions
                .iter()
                .any(|session| session.task_session_id == *id && session.launch_identity.is_some())
        }) {
            return Err(error(format!(
                "task {task_id} now has a launch identity to verify"
            )));
        }

        if let Some(id) = &expected.delegation_id {
            if !self.delegation(id).is_some_and(|delegation| {
                matches!(&delegation.child, DelegationChild::TaskSession {
                    task_id: child, task_session_id: session_id, ..
                } if child == task_id && session_id == &expected.session_id)
            }) {
                return Err(error(format!(
                    "task {task_id}'s worker delegation changed; open it again"
                )));
            }
        }

        let mut candidate = self.document.as_ref().clone();
        let (task_row, task) = candidate
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, task)| task.task_id == task_id)
            .expect("attested task exists in candidate");
        task.worker_recovery_fences
            .retain(|fence| fence != expected);
        task.worker_folder_releases.push(WorkerFolderRelease {
            fence: expected.clone(),
            folder: folder.to_path_buf(),
            actor: actor.to_string(),
            attested_at: timestamp.to_string(),
            task_updated_at: expected_updated_at.to_string(),
            disposition: WorkerFolderReleaseDisposition::OwnerAttested,
        });
        let delegation = expected.delegation_id.as_ref().and_then(|id| {
            candidate
                .delegations
                .iter_mut()
                .enumerate()
                .find(|(_, delegation)| delegation.delegation_id == *id)
        });
        let delegation_row = delegation.as_ref().map(|(row, _)| *row);
        resolve_worker(
            task,
            expected.session_id.as_deref(),
            delegation.map(|(_, record)| record),
            WorkerResolution::OwnerAttested,
            timestamp,
        );
        task.updated_at = timestamp.to_string();
        self.commit_candidate(candidate, &[task_row], delegation_row.as_slice())?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "worker_recovery_tests.rs"]
mod tests;
