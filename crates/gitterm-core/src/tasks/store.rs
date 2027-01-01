use std::sync::Arc;
#[path = "worker_recovery.rs"]
mod worker_recovery;
pub use worker_recovery::{WorkerRecoveryEvidence, WorkerRecoveryTarget};

#[cfg(test)]
thread_local! {
    pub(crate) static WORKER_DELEGATION_ROWS_SCANNED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    pub(crate) static WORKER_FINALITY_ROWS_SCANNED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

use super::model::*;
use super::{validate_task, validate_task_transition};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::{fs, io};
#[cfg(any(feature = "agent-host", test))]
use std::{fs::OpenOptions, io::Write};

fn open_worker_delegation(delegation: &Delegation) -> bool {
    delegation.status.accepts_completion()
        && !(delegation.status == DelegationStatus::Interrupted && delegation.has_result())
}

#[derive(Debug)]
pub struct TaskStoreError {
    operation: &'static str,
    path: PathBuf,
    detail: String,
}

impl TaskStoreError {
    pub(crate) fn new(
        operation: &'static str,
        path: impl Into<PathBuf>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            operation,
            path: path.into(),
            detail: detail.into(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn operation(&self) -> &str {
        self.operation
    }
}

impl fmt::Display for TaskStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "failed to {} task store {}: {}",
            self.operation,
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for TaskStoreError {}

type CommitCallback = dyn Fn(&TaskStore, &[usize], &[usize]) + Send + Sync;

#[derive(Clone)]
struct CommitObserver(Arc<CommitCallback>);

impl std::fmt::Debug for CommitObserver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CommitObserver")
    }
}

#[derive(Debug)]
pub struct TaskStore {
    path: PathBuf,
    document: Arc<TaskStoreDocument>,
    commit_observer: Option<CommitObserver>,
    pending_delivery_rows: Vec<usize>,
    // An accepted prompt must not be resent just because its receipt could not
    // be written. Any successful store commit also persists these receipts.
    delivery_ack_pending: bool,
    /// See [`TaskStore::revision`].
    revision: u64,
    read_only: bool,
    #[cfg(test)]
    write_count: std::sync::atomic::AtomicUsize,
}

/// Process-wide, so a reloaded store never repeats an earlier store's value.
static NEXT_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_revision() -> u64 {
    NEXT_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl TaskStore {
    pub fn path_for_config_root(config_root: &Path) -> PathBuf {
        config_root.join(TASKS_FILE_NAME)
    }

    #[cfg(any(feature = "agent-host", test))]
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, TaskStoreError> {
        Self::load_snapshot(path.into())
    }

    fn load_snapshot(path: PathBuf) -> Result<Self, TaskStoreError> {
        let document = crate::file_read_cache::read(&path, || Self::read_document(&path))?;
        Ok(Self::from_document(path, document))
    }
    /// A desktop projection of the agent's durable task state.
    pub fn load_read_only(path: impl Into<PathBuf>) -> Result<Self, TaskStoreError> {
        let mut store = Self::load_snapshot(path.into())?;
        store.read_only = true;
        Ok(store)
    }

    pub fn empty_read_only() -> Self {
        let mut store = Self::from_document(PathBuf::new(), TaskStoreDocument::default());
        store.read_only = true;
        store
    }
    fn read_document(path: &Path) -> Result<TaskStoreDocument, TaskStoreError> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(TaskStoreDocument::default())
            }
            Err(error) => return Err(TaskStoreError::new("read", path, error.to_string())),
        };
        Self::decode_document(path, &bytes)
    }

    /// Validate the same bytes that will be committed by the task-store handoff.
    #[cfg(feature = "agent-host")]
    pub fn from_handoff_bytes(
        source: &Path,
        destination: &Path,
        bytes: &[u8],
    ) -> Result<Self, TaskStoreError> {
        let document = Self::decode_document(source, bytes)?;
        Ok(Self::from_document(destination.into(), document))
    }

    fn decode_document(path: &Path, bytes: &[u8]) -> Result<TaskStoreDocument, TaskStoreError> {
        let document: TaskStoreDocument = serde_json::from_slice(bytes)
            .map_err(|error| TaskStoreError::new("decode", path, error.to_string()))?;
        validate_document(&document)
            .map_err(|detail| TaskStoreError::new("validate", path, detail))?;
        Ok(document)
    }
    fn from_document(path: PathBuf, document: TaskStoreDocument) -> Self {
        Self {
            path,
            document: Arc::new(document),
            commit_observer: None,
            pending_delivery_rows: Vec::new(),
            delivery_ack_pending: false,
            revision: next_revision(),
            read_only: false,
            #[cfg(test)]
            write_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }
    /// Read-only background consumers share the complete store on cache hits.
    /// Mutating callers keep using `load`, with its existing independent value.
    pub fn load_shared(path: impl Into<PathBuf>) -> Result<std::sync::Arc<Self>, TaskStoreError> {
        let path = path.into();
        crate::file_read_cache::read(&path, || {
            Self::read_document(&path).map(|document| {
                let mut store = Self::from_document(path.clone(), document);
                store.read_only = true;
                std::sync::Arc::new(store)
            })
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Changes whenever the document does (load or commit), and differs
    /// between stores, so a reader can key what it derives from the tasks
    /// on it instead of rescanning them.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn tasks(&self) -> &[TaskRecord] {
        &self.document.tasks
    }

    pub fn get(&self, task_id: &str) -> Option<&TaskRecord> {
        self.document
            .tasks
            .iter()
            .find(|task| task.task_id == task_id)
    }

    /// Share the committed state without copying or reopening tasks.json.
    #[cfg(feature = "runtime")]
    pub fn shared_committed_view(&self) -> Arc<Self> {
        Arc::new(Self {
            path: self.path.clone(),
            document: self.document.clone(),
            commit_observer: None,
            pending_delivery_rows: Vec::new(),
            delivery_ack_pending: false,
            revision: self.revision,
            read_only: true,
            #[cfg(test)]
            write_count: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Slots are stable across commits: tasks and delegations are appended,
    /// and existing records are replaced in place.
    #[cfg(feature = "runtime")]
    #[cfg(feature = "agent-host")]
    pub(crate) fn observe_commits(
        &mut self,
        observer: impl Fn(&TaskStore, &[usize], &[usize]) + Send + Sync + 'static,
    ) {
        self.commit_observer = Some(CommitObserver(Arc::new(observer)));
    }

    #[cfg(feature = "agent-host")]
    pub fn add_commit_observer(
        &mut self,
        observer: impl Fn(&TaskStore, &[usize], &[usize]) + Send + Sync + 'static,
    ) {
        let previous = self.commit_observer.take();
        self.observe_commits(move |store, tasks, delegations| {
            if let Some(previous) = &previous {
                (previous.0)(store, tasks, delegations);
            }
            observer(store, tasks, delegations);
        });
    }

    fn publish_commit(&mut self, tasks: &[usize], delegations: &[usize]) {
        if let Some(observer) = self.commit_observer.clone() {
            let mut pending = std::mem::take(&mut self.pending_delivery_rows);
            if pending.is_empty() {
                (observer.0)(self, tasks, delegations);
            } else {
                pending.extend_from_slice(delegations);
                (observer.0)(self, tasks, &pending);
            }
        }
        self.pending_delivery_rows.clear();
    }

    /// Called after preset migration, when no configured Gemini preset remains.
    /// Historical executions and conversations keep their original provider.
    pub fn migrate_queued_gemini_presets(&mut self) -> Result<(), TaskStoreError> {
        let mut candidate = self.document.as_ref().clone();
        let mut migrated = HashSet::new();
        let migrate = |harness: &mut Option<HarnessSelection>| {
            if let Some(HarnessSelection {
                kind: HarnessKind::TerminalPreset { preset_name },
                ..
            }) = harness
            {
                if preset_name == "Gemini" {
                    *preset_name = "Antigravity".into();
                    return true;
                }
            }
            false
        };
        for task in &mut candidate.tasks {
            if task.lifecycle == TaskLifecycle::Queued && migrate(&mut task.harness) {
                migrated.insert(task.task_id.clone());
                for attempt in &mut task.attempts {
                    if attempt.state == AttemptState::Queued {
                        migrate(&mut attempt.harness);
                    }
                }
            }
        }
        if migrated.is_empty() {
            return Ok(());
        }
        for delegation in &mut candidate.delegations {
            if delegation.status.accepts_completion() {
                if let DelegationChild::TaskSession {
                    task_id,
                    task_session_id: None,
                    preset_name: Some(name),
                    ..
                } = &mut delegation.child
                {
                    if migrated.contains(task_id) && name == "Gemini" {
                        *name = "Antigravity".into();
                    }
                }
            }
        }
        self.commit_candidate(candidate, &[], &[])
    }

    pub fn insert(&mut self, task: TaskRecord) -> Result<(), TaskStoreError> {
        if self.get(&task.task_id).is_some() {
            return Err(TaskStoreError::new(
                "insert",
                &self.path,
                format!("task {} already exists", task.task_id),
            ));
        }
        let mut candidate = self.document.as_ref().clone();
        let index = candidate.tasks.len();
        candidate.tasks.push(task);
        self.commit_candidate(candidate, &[index], &[])
    }

    pub fn replace(&mut self, task: TaskRecord) -> Result<(), TaskStoreError> {
        self.replace_many(vec![task])
    }

    /// Validate and persist related replacements in one atomic store write.
    /// On failure neither the in-memory document nor the file is replaced.
    pub fn replace_many(&mut self, tasks: Vec<TaskRecord>) -> Result<(), TaskStoreError> {
        if tasks.is_empty() {
            return Ok(());
        }
        let mut candidate = self.document.as_ref().clone();
        let slots = (tasks.len() > 1).then(|| {
            self.tasks()
                .iter()
                .enumerate()
                .map(|(slot, task)| (task.task_id.as_str(), slot))
                .collect::<HashMap<_, _>>()
        });
        let mut changed = Vec::with_capacity(tasks.len());
        for task in tasks {
            let index = match &slots {
                Some(slots) => slots.get(task.task_id.as_str()).copied(),
                None => self
                    .tasks()
                    .iter()
                    .position(|existing| existing.task_id == task.task_id),
            };
            let Some(index) = index else {
                return Err(TaskStoreError::new(
                    "replace",
                    &self.path,
                    format!("task {} does not exist", task.task_id),
                ));
            };
            let previous = &candidate.tasks[index];
            validate_task_transition(previous, &task)
                .map_err(|detail| TaskStoreError::new("replace", &self.path, detail))?;
            candidate.tasks[index] = task;
            changed.push(index);
        }
        self.commit_candidate(candidate, &changed, &[])
    }

    pub fn archive(&mut self, task_id: &str, timestamp: &str) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "archive",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.lifecycle = TaskLifecycle::Archived;
        task.archived_at = Some(timestamp.to_string());
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    pub fn begin_worktree_preparation(
        &mut self,
        task_id: &str,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "begin worktree preparation in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.lifecycle = TaskLifecycle::Preparing;
        task.worktree = TaskWorktree {
            state: TaskWorktreeState::Preparing,
            path: None,
        };
        task.last_error = None;
        task.attention = TaskAttention::default();
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    pub fn complete_worktree_preparation(
        &mut self,
        task_id: &str,
        prepared: CompletedWorktreePreparation,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        if !prepared.path.is_absolute() {
            return Err(TaskStoreError::new(
                "complete worktree preparation in",
                &self.path,
                format!(
                    "task {task_id} prepared worktree path {} is not absolute",
                    prepared.path.display()
                ),
            ));
        }
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "complete worktree preparation in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.repository = prepared.repository;
        task.base = prepared.base;
        task.branch = prepared.branch;
        task.worktree = TaskWorktree {
            state: TaskWorktreeState::Ready,
            path: Some(prepared.path),
        };
        task.lifecycle = TaskLifecycle::Ready;
        task.last_error = None;
        task.attention = TaskAttention::default();
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    /// Clear a task's worktree record after cleanup removed the working copy.
    /// Sessions and their conversation references are deliberately untouched —
    /// transcripts must stay auditable after the working copy is gone, and a
    /// re-prepared worktree makes them resumable again.
    pub fn clear_worktree(&mut self, task_id: &str, timestamp: &str) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "clear worktree in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.worktree = TaskWorktree::default();
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    /// Records that a prepared worktree no longer exists on disk — removed
    /// outside GitTerm (an agent ran `git worktree remove`, a manual
    /// cleanup). The path is kept so the overview can still name it.
    pub fn mark_worktree_missing(
        &mut self,
        task_id: &str,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "mark worktree missing in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        if task.worktree.state == TaskWorktreeState::Missing {
            return Ok(());
        }
        task.worktree.state = TaskWorktreeState::Missing;
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    pub fn fail_worktree_preparation(
        &mut self,
        task_id: &str,
        detail: String,
        cleanup_path: Option<PathBuf>,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "fail worktree preparation in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.worktree = TaskWorktree {
            state: if cleanup_path.is_some() {
                TaskWorktreeState::CleanupRequired
            } else {
                TaskWorktreeState::Unprepared
            },
            path: cleanup_path,
        };
        task.lifecycle = TaskLifecycle::Failed;
        task.last_error = Some(detail);
        task.attention = TaskAttention::raised(
            TaskAttentionReason::ExecutionFailed,
            &task.attention,
            timestamp,
        );
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    pub fn record_resumable_error(
        &mut self,
        task_id: &str,
        detail: String,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "record resumable error in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.last_error = Some(detail);
        task.attention = TaskAttention::raised(
            TaskAttentionReason::ExecutionFailed,
            &task.attention,
            timestamp,
        );
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    pub fn upsert_session(
        &mut self,
        task_id: &str,
        session: TaskSessionRecord,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "record session in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        update_task_session(&mut task, session, timestamp);
        self.replace(task)
    }

    /// Remember the harness a deferred launch asked for, so a queue entry
    /// that survives a restart relaunches with the same preset instead of
    /// falling back to the first configured one. No lifecycle change — the
    /// Queued signal follows separately.
    pub fn record_requested_harness(
        &mut self,
        task_id: &str,
        harness: HarnessSelection,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "record requested harness in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        task.harness = Some(harness);
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    /// Record what a task has delivered (latest commit, discovered PR).
    /// Unchanged state is a no-op — discovery runs on every overview visit,
    /// and rewriting an identical record would churn `updated_at` (which
    /// drives rail ordering) and the on-disk file for nothing.
    pub fn record_delivery(
        &mut self,
        task_id: &str,
        delivery: DeliveryState,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "record delivery in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        if task.delivery == delivery {
            return Ok(());
        }
        task.delivery = delivery;
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    pub fn update_handoff(
        &mut self,
        task_id: &str,
        handoff: TaskHandoff,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        self.update_handoff_and_report(task_id, handoff, timestamp, None, None)
    }

    #[cfg(feature = "agent-host")]
    pub(crate) fn save_acp_worker_completion(
        &mut self,
        task_id: &str,
        session_id: &str,
        completion: AcpWorkerCompletion,
        close_delegation: Option<&str>,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "save ACP worker completion in";
        let error = |detail| TaskStoreError::new(OPERATION, &self.path, detail);
        let mut candidate = self.document.as_ref().clone();
        let (task_index, task) = candidate
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, task)| task.task_id == task_id)
            .ok_or_else(|| error(format!("task {task_id} does not exist")))?;
        let worker = task
            .sessions
            .iter_mut()
            .find(|session| session.task_session_id == session_id)
            .and_then(|session| session.worker.as_deref_mut())
            .filter(|worker| worker.guarded && worker.report.is_none() && worker.exit.is_none())
            .ok_or_else(|| error(format!("session {session_id} has no open worker guard")))?;
        if completion.end.is_none() {
            if let Some(report) = &completion.report {
                task.handoff = Some(report.handoff.clone());
            }
        }
        worker.acp_completion = Some(Box::new(completion));
        task.updated_at = timestamp.to_string();
        let delegation_index = if let Some(id) = close_delegation {
            let (index, mut delegation) = self.delegation_for_update(OPERATION, id)?;
            if !matches!(&delegation.child, DelegationChild::TaskSession {
                task_id: child, task_session_id: Some(session), ..
            } if child == task_id && session == session_id)
            {
                return Err(error(format!(
                    "delegation {id} does not own worker session {session_id}"
                )));
            }
            // The existing timer scan reads this alongside the execution deadline.
            delegation.acp_close_deadline_unix_ms =
                Some(worker_deadline(timestamp, 3).map_err(error)?);
            candidate.delegations[index] = delegation;
            Some(index)
        } else {
            None
        };
        self.commit_candidate(candidate, &[task_index], delegation_index.as_slice())
    }

    pub(crate) fn acp_worker_completion(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<&AcpWorkerCompletion> {
        self.get(task_id)?
            .sessions
            .iter()
            .find(|session| session.task_session_id == session_id)?
            .worker
            .as_ref()?
            .acp_completion
            .as_deref()
    }

    /// Persist the task's handoff and its delegation result in the same commit.
    /// An interrupted write cannot leave a finished handoff on a running worker.
    pub(crate) fn update_handoff_and_report(
        &mut self,
        task_id: &str,
        mut handoff: TaskHandoff,
        timestamp: &str,
        report: Option<(&str, HandoffStatus)>,
        worker_report: Option<(&str, WorkerReportStatus)>,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "update handoff in";
        let mut candidate = self.document.as_ref().clone();
        let (task_index, task) = candidate
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, task)| task.task_id == task_id)
            .ok_or_else(|| {
                TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!("task {task_id} does not exist"),
                )
            })?;
        if handoff.summary.trim().is_empty() {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                format!("task {task_id} handoff summary is empty"),
            ));
        }
        if let Some((session_id, status)) = worker_report {
            let session = task
                .sessions
                .iter_mut()
                .find(|session| session.task_session_id == session_id)
                .ok_or_else(|| {
                    TaskStoreError::new(
                        OPERATION,
                        &self.path,
                        format!("task {task_id} has no session {session_id}"),
                    )
                })?;
            let worker = session.worker.get_or_insert_with(Default::default);
            if worker.report.is_some() || worker.exit.is_some() {
                return Err(TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!("task {task_id} session {session_id} is already finished"),
                ));
            }
            handoff.updated_by_session_id = Some(session_id.to_owned());
            worker.report = Some(WorkerReport {
                status,
                handoff: handoff.clone(),
            });
            let lifecycle = match status {
                WorkerReportStatus::Done => TaskLifecycle::Completed,
                WorkerReportStatus::Blocked => TaskLifecycle::WaitingForInput,
            };
            update_task_lifecycle(task, lifecycle, None, timestamp)
                .map_err(|error| TaskStoreError::new(OPERATION, &self.path, error))?;
        }
        let mut reported = None;
        if let Some((id, status)) = report {
            let (index, mut delegation) = self.delegation_for_update(OPERATION, id)?;
            if !matches!(&delegation.child, DelegationChild::TaskSession { task_id: child, .. } if child == task_id)
            {
                return Err(TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!("delegation {id} does not belong to task {task_id}"),
                ));
            }
            let outcome = match status {
                HandoffStatus::Done => DelegationStatus::Completed,
                HandoffStatus::Blocked => DelegationStatus::Blocked,
                HandoffStatus::Progress => unreachable!("progress does not publish a report"),
            };
            update_delegation_result(
                &mut delegation,
                outcome,
                crate::delegations::worker_result(handoff.clone()),
                timestamp,
            )
            .map_err(|error| TaskStoreError::new(OPERATION, &self.path, error))?;
            candidate.delegations[index] = delegation;
            reported = Some(index);
        }
        task.handoff = Some(handoff);
        task.updated_at = timestamp.to_string();
        self.commit_candidate(candidate, &[task_index], reported.as_slice())
    }

    pub fn begin_attempt(
        &mut self,
        task_id: &str,
        attempt: TaskExecutionAttempt,
        lifecycle: TaskLifecycle,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        if !attempt.state.is_active() {
            return Err(TaskStoreError::new(
                "begin attempt in",
                &self.path,
                format!("attempt {} is not active", attempt.attempt_id),
            ));
        }
        if !lifecycle.is_active() || attempt.state.lifecycle() != lifecycle {
            return Err(TaskStoreError::new(
                "begin attempt in",
                &self.path,
                format!(
                    "attempt {} state {:?} does not match active task lifecycle {:?}",
                    attempt.attempt_id, attempt.state, lifecycle
                ),
            ));
        }
        let mut task = self.get(task_id).cloned().ok_or_else(|| {
            TaskStoreError::new(
                "begin attempt in",
                &self.path,
                format!("task {task_id} does not exist"),
            )
        })?;
        if task.active_attempt_id.is_some()
            || task.attempts.iter().any(|item| item.state.is_active())
        {
            return Err(TaskStoreError::new(
                "begin attempt in",
                &self.path,
                format!("task {task_id} already has an active attempt"),
            ));
        }
        task.active_attempt_id = Some(attempt.attempt_id.clone());
        task.executor = attempt.executor.clone();
        task.harness = attempt.harness.clone();
        task.attempts.push(attempt);
        task.lifecycle = lifecycle;
        task.last_error = None;
        task.updated_at = timestamp.to_string();
        self.replace(task)
    }

    /// Apply a lifecycle observation derived from a live session (harness
    /// stream state, terminal-title heuristics, session end). Unlike
    /// `replace`, a signal may hop through an unobserved `Running`: an agent
    /// asking for input — or erroring — from a `Ready` task necessarily ran
    /// first, even if the start itself was never observed. From a state that
    /// already records an outcome (`Failed`, `Stopped`, ...), only a *live*
    /// signal may hop (the session demonstrably resumed); an outcome signal
    /// gets no hop there, so a worse outcome (`Failed`) is never overwritten
    /// by a later `Completed` from a sibling session. Attempt records are
    /// maintained alongside: entering an active state opens (or updates) the
    /// active attempt, an outcome closes it. Invalid signals are errors for
    /// the caller to log — never silently applied.
    ///
    /// Returns whether the record changed.
    pub fn record_lifecycle_signal(
        &mut self,
        task_id: &str,
        target: TaskLifecycle,
        last_error: Option<String>,
        timestamp: &str,
    ) -> Result<bool, TaskStoreError> {
        let Some(index) = self
            .document
            .tasks
            .iter()
            .position(|task| task.task_id == task_id)
        else {
            return Err(TaskStoreError::new(
                "record lifecycle signal in",
                &self.path,
                format!("task {task_id} does not exist"),
            ));
        };
        let current = self.document.tasks[index].lifecycle;
        if current == target && last_error.is_none() {
            return Ok(false);
        }
        let mut candidate = self.document.as_ref().clone();
        let task = &mut candidate.tasks[index];
        update_task_lifecycle(task, target, last_error, timestamp).map_err(|error| {
            TaskStoreError::new("record lifecycle signal in", &self.path, error)
        })?;
        let mut changed = Vec::new();
        if current == TaskLifecycle::Queued && target == TaskLifecycle::Ready {
            for (row, delegation) in candidate.delegations.iter_mut().enumerate() {
                if delegation
                    .status
                    .can_transition_to(&DelegationStatus::Cancelled)
                    && matches!(&delegation.child, DelegationChild::TaskSession {
                        task_id: child, task_session_id: None, ..
                    } if child == task_id)
                {
                    delegation.status = DelegationStatus::Cancelled;
                    delegation.worker_recovery_required = false;
                    delegation.updated_at = timestamp.to_string();
                    changed.push(row);
                }
            }
        }
        if current == TaskLifecycle::Queued && target == TaskLifecycle::Failed {
            let message = task
                .last_error
                .clone()
                .unwrap_or_else(|| "Queued worker could not start".into());
            for (row, delegation) in candidate.delegations.iter_mut().enumerate() {
                if delegation.status.accepts_completion()
                    && matches!(&delegation.child, DelegationChild::TaskSession {
                        task_id: child, ..
                    } if child == task_id)
                {
                    delegation.status = DelegationStatus::Failed {
                        message: message.clone(),
                    };
                    delegation.updated_at = timestamp.to_string();
                    changed.push(row);
                    delegation.record_worker_failure(timestamp);
                }
            }
        }
        self.commit_candidate(candidate, &[index], &changed)?;
        Ok(true)
    }

    /// Persist a progress snapshot (and optionally refreshed changed-file
    /// counts). Returns `Ok(false)` without touching the file when nothing
    /// differs — callers flush on a timer and must be able to fire this
    /// repeatedly without churning `tasks.json`.
    pub fn update_progress(
        &mut self,
        task_id: &str,
        mut progress: TaskProgress,
        changes: Option<ChangedFilesSummary>,
        timestamp: &str,
    ) -> Result<bool, TaskStoreError> {
        let Some(index) = self
            .document
            .tasks
            .iter()
            .position(|task| task.task_id == task_id)
        else {
            return Err(TaskStoreError::new(
                "update progress in",
                &self.path,
                format!("task {task_id} does not exist"),
            ));
        };
        let current = &self.document.tasks[index];
        progress.last_activity_at = clamp_activity_to_session_start(
            progress.last_activity_at.as_deref(),
            current
                .sessions
                .iter()
                .map(|session| session.created_at.as_str()),
        );
        let progress_unchanged = current.progress.as_ref() == Some(&progress);
        let changes_unchanged = changes
            .as_ref()
            .is_none_or(|summary| *summary == current.changes);
        if progress_unchanged && changes_unchanged {
            return Ok(false);
        }
        let mut candidate = self.document.as_ref().clone();
        let task = &mut candidate.tasks[index];
        task.progress = Some(progress);
        if let Some(summary) = changes {
            task.changes = summary;
        }
        task.updated_at = timestamp.to_string();
        self.commit_candidate(candidate, &[index], &[])?;
        Ok(true)
    }

    /// The user visited the task: clear the unread badge, and drop a
    /// `CompletedUnread` reason entirely — completion attention exists only
    /// until it is seen. State-backed reasons (a failure, an interruption)
    /// survive the visit; they clear when the underlying state resolves.
    /// Returns `Ok(false)` without touching the file when nothing changes —
    /// callers fire this on every visit and periodic tick.
    pub fn acknowledge_attention(
        &mut self,
        task_id: &str,
        timestamp: &str,
    ) -> Result<bool, TaskStoreError> {
        let Some(index) = self
            .document
            .tasks
            .iter()
            .position(|task| task.task_id == task_id)
        else {
            return Err(TaskStoreError::new(
                "acknowledge attention in",
                &self.path,
                format!("task {task_id} does not exist"),
            ));
        };
        let current = &self.document.tasks[index];
        let clear_reason = current.attention.reason == Some(TaskAttentionReason::CompletedUnread);
        if !current.attention.unread && !clear_reason {
            return Ok(false);
        }
        let mut candidate = self.document.as_ref().clone();
        let task = &mut candidate.tasks[index];
        task.attention.unread = false;
        if clear_reason {
            task.attention.reason = None;
        }
        task.updated_at = timestamp.to_string();
        self.commit_candidate(candidate, &[index], &[])?;
        Ok(true)
    }

    /// The user explicitly dismissed the task's attention from the inbox:
    /// drop the reason and the unread badge outright, state-backed or not.
    /// Stronger than [`Self::acknowledge_attention`] — a dismissal is a
    /// deliberate "stop flagging this"; the underlying lifecycle still tells
    /// the truth in the task rail. Returns `Ok(false)` without touching the
    /// file when there is nothing to dismiss.
    pub fn dismiss_attention(
        &mut self,
        task_id: &str,
        timestamp: &str,
    ) -> Result<bool, TaskStoreError> {
        let Some(index) = self
            .document
            .tasks
            .iter()
            .position(|task| task.task_id == task_id)
        else {
            return Err(TaskStoreError::new(
                "dismiss attention in",
                &self.path,
                format!("task {task_id} does not exist"),
            ));
        };
        let current = &self.document.tasks[index];
        if current.attention.reason.is_none() && !current.attention.unread {
            return Ok(false);
        }
        let mut candidate = self.document.as_ref().clone();
        let task = &mut candidate.tasks[index];
        task.attention = TaskAttention::default();
        task.updated_at = timestamp.to_string();
        self.commit_candidate(candidate, &[index], &[])?;
        Ok(true)
    }

    /// Marks local executions that were active when GitTerm stopped as
    /// interrupted, and in the same write turns requested or running Codex
    /// delegations into `Interrupted` (no runner survives a restart). A
    /// worker delegation whose task still exists is left as it was: the
    /// worker's tab comes back and may still report (TRU-142 S6). The
    /// returned count is tasks only; see `interrupted_delegations` for the
    /// delegations this touched.
    pub fn reconcile_after_restart(&mut self, timestamp: &str) -> Result<usize, TaskStoreError> {
        self.reconcile_startup(timestamp, reconcile_legacy_delegations)
    }

    fn reconcile_startup(
        &mut self,
        timestamp: &str,
        reconcile_delegations: impl FnOnce(&mut TaskStoreDocument, &str) -> usize,
    ) -> Result<usize, TaskStoreError> {
        let mut candidate = self.document.as_ref().clone();
        let changed_delegations = reconcile_delegations(&mut candidate, timestamp);
        let mut reconciled = 0;
        for task in &mut candidate.tasks {
            if task.executor != ExecutorTarget::Local || !task.lifecycle.is_active() {
                continue;
            }
            // A queued task had nothing running to interrupt — it stays
            // queued and rejoins the launch queue on startup.
            if task.lifecycle == TaskLifecycle::Queued {
                continue;
            }
            for attempt in &mut task.attempts {
                if attempt.executor == ExecutorTarget::Local && attempt.state.is_active() {
                    attempt.state = AttemptState::Interrupted;
                    attempt.ended_at = Some(timestamp.to_string());
                    attempt.failure =
                        Some("GitTerm restarted while this local execution was active".to_string());
                }
            }
            task.active_attempt_id = None;
            task.lifecycle = TaskLifecycle::Interrupted;
            task.updated_at = timestamp.to_string();
            task.attention =
                TaskAttention::raised(TaskAttentionReason::Interrupted, &task.attention, timestamp);
            task.last_error =
                Some("GitTerm restarted while this local execution was active".to_string());
            reconciled += 1;
        }
        if reconciled > 0 || changed_delegations > 0 {
            let tasks: Vec<_> = (0..candidate.tasks.len()).collect();
            let delegations: Vec<_> = (0..candidate.delegations.len()).collect();
            self.commit_candidate(candidate, &tasks, &delegations)?;
        }
        Ok(reconciled)
    }

    /// Delegations interrupted by a restart, newest first, for the parent
    /// tab or inbox to offer Re-run.
    pub fn interrupted_delegations(&self) -> Vec<&Delegation> {
        self.document
            .delegations
            .iter()
            .rev()
            .filter(|delegation| delegation.status == DelegationStatus::Interrupted)
            .collect()
    }

    pub fn delegations_blocking_stopped_archive(&self) -> HashSet<&str> {
        self.delegations()
            .iter()
            .filter(|delegation| delegation.blocks_stopped_archive())
            .filter_map(|delegation| delegation.child.task_id())
            .collect()
    }

    pub fn delegation_task_archived(&self, delegation: &Delegation) -> bool {
        delegation
            .child
            .task_id()
            .and_then(|id| self.get(id))
            .is_some_and(|task| task.lifecycle == TaskLifecycle::Archived)
    }

    pub fn delegations(&self) -> &[Delegation] {
        &self.document.delegations
    }

    pub fn delegation(&self, delegation_id: &str) -> Option<&Delegation> {
        #[cfg(test)]
        WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.set(rows.get() + self.delegations().len()));
        self.document
            .delegations
            .iter()
            .find(|delegation| delegation.delegation_id == delegation_id)
    }

    /// Restores the original timer, including legacy records written before
    /// deadlines were persisted. A missing/malformed legacy start is an error.
    pub fn worker_time_limit(
        &self,
        delegation_id: &str,
    ) -> Result<Option<WorkerTimeLimit>, String> {
        let delegation = self
            .delegation(delegation_id)
            .ok_or_else(|| format!("delegation {delegation_id} does not exist"))?;
        let DelegationChild::TaskSession {
            task_id,
            task_session_id: Some(session_id),
            ..
        } = &delegation.child
        else {
            return Ok(None);
        };
        let Some(minutes) = delegation.options.time_limit_minutes else {
            return Ok(None);
        };
        if !delegation.status.is_active() {
            return Ok(None);
        }
        let deadline_unix_ms = match delegation.time_limit_deadline_unix_ms {
            Some(deadline) => deadline,
            None => {
                let session = self
                    .get(task_id)
                    .and_then(|task| {
                        task.sessions.iter().find(|session| &session.task_session_id == session_id)
                    })
                    .ok_or_else(|| {
                        format!("delegation {delegation_id}: task {task_id} has no worker session {session_id} to restore its time limit")
                    })?;
                worker_deadline(&session.created_at, minutes)
                    .map_err(|error| format!("delegation {delegation_id}: {error}"))?
            }
        };
        Ok(Some(WorkerTimeLimit {
            delegation_id: delegation_id.to_string(),
            session_id: session_id.clone(),
            deadline_unix_ms,
        }))
    }

    /// Delegations requested by one parent session, newest first. The store
    /// appends on insert, so newest means most recently inserted.
    pub fn delegations_for_parent(&self, session_uid: &str) -> Vec<&Delegation> {
        self.document
            .delegations
            .iter()
            .rev()
            .filter(|delegation| delegation.parent.session_uid == session_uid)
            .collect()
    }

    pub fn insert_delegation(&mut self, delegation: Delegation) -> Result<(), TaskStoreError> {
        let id = delegation.delegation_id.as_str();
        if self.delegation(id).is_some() {
            return Err(TaskStoreError::new(
                "insert delegation into",
                &self.path,
                format!("delegation {id} already exists"),
            ));
        }
        if !delegation.status.is_active()
            || delegation.result.is_some()
            || delegation.is_delivered()
            || delegation.dismissed_at.is_some()
        {
            return Err(TaskStoreError::new(
                "insert delegation into",
                &self.path,
                format!(
                    "delegation {id} must be inserted requested or running, without a result or delivery; it is {}",
                    delegation.status.label()
                ),
            ));
        }
        if let Some(previous) = delegation.previous.as_deref() {
            if self.delegation(previous).is_none() {
                return Err(TaskStoreError::new(
                    "insert delegation into",
                    &self.path,
                    format!("delegation {id} follows unknown delegation {previous}"),
                ));
            }
        }
        if let DelegationChild::TaskSession { task_id, .. } = &delegation.child {
            if self.get(task_id).is_none() {
                return Err(TaskStoreError::new(
                    "insert delegation into",
                    &self.path,
                    format!("delegation {id} names unknown task {task_id}"),
                ));
            }
        }
        let mut candidate = self.document.as_ref().clone();
        let mut changed = Vec::new();
        if let DelegationChild::TaskSession { task_id, .. } = &delegation.child {
            for (row, previous) in candidate.delegations.iter_mut().enumerate() {
                if previous.status == DelegationStatus::Blocked
                    && matches!(&previous.child, DelegationChild::TaskSession { task_id: child, .. } if child == task_id)
                {
                    previous.status = DelegationStatus::Completed;
                    previous.superseded_by = Some(delegation.delegation_id.clone());
                    previous.updated_at = delegation.created_at.clone();
                    changed.push(row);
                }
            }
        }
        changed.push(candidate.delegations.len());
        candidate.delegations.push(delegation);
        self.commit_candidate(candidate, &[], &changed)
    }

    /// Moves a delegation through its non-terminal lifecycle. `Completed`
    /// is rejected here: use `complete_delegation`, which carries the result.
    pub fn set_delegation_status(
        &mut self,
        delegation_id: &str,
        status: DelegationStatus,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "set delegation status in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        if !delegation.status.can_transition_to(&status) {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                format!(
                    "delegation {delegation_id} cannot move from {} to {}",
                    delegation.status.label(),
                    status.label()
                ),
            ));
        }
        if status == DelegationStatus::Cancelled {
            delegation.worker_recovery_required = false;
        }
        delegation.status = status;
        delegation.record_worker_failure(timestamp);
        delegation.updated_at = timestamp.to_string();
        self.commit_delegation(index, delegation)
    }

    /// Settle a time limit so delivery can proceed and the owner can stop
    /// the worker. A staged ACP outcome takes precedence over the timeout.
    pub fn stop_delegation_at_time_limit(
        &mut self,
        delegation_id: &str,
        message: String,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "stop a delegation at its time limit in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        let status = DelegationStatus::Failed { message };
        if !delegation.status.can_transition_to(&status) {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                format!(
                    "delegation {delegation_id} is {} and cannot be stopped",
                    delegation.status.label()
                ),
            ));
        }
        if let DelegationChild::TaskSession {
            task_id,
            task_session_id: Some(session_id),
            ..
        } = &delegation.child
        {
            if delegation.result.is_none()
                && self
                    .acp_worker_completion(task_id, session_id)
                    .is_some_and(|completion| {
                        completion.report.is_some() || completion.end.is_some()
                    })
            {
                let mut candidate = self.document.as_ref().clone();
                let (task_index, task) = candidate
                    .tasks
                    .iter_mut()
                    .enumerate()
                    .find(|(_, task)| &task.task_id == task_id)
                    .expect("staged ACP completion belongs to this task");
                worker_recovery::resolve_worker(
                    task,
                    Some(session_id),
                    Some(&mut candidate.delegations[index]),
                    worker_recovery::WorkerResolution::Unverified(WorkerExitDisposition::TimedOut),
                    timestamp,
                );
                return self.commit_candidate(candidate, &[task_index], &[index]);
            }
        }
        delegation.status = status;
        delegation.record_worker_failure(timestamp);
        delegation.time_limit_reached_at = Some(timestamp.to_string());
        delegation.updated_at = timestamp.to_string();
        self.commit_delegation(index, delegation)
    }

    /// Records the child's result. A delegation that already completed,
    /// failed or was cancelled is an error, never a silent overwrite.
    pub fn complete_delegation(
        &mut self,
        delegation_id: &str,
        result: DelegationResult,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "complete delegation in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        update_delegation_result(
            &mut delegation,
            DelegationStatus::Completed,
            result,
            timestamp,
        )
        .map_err(|error| TaskStoreError::new(OPERATION, &self.path, error))?;
        self.commit_delegation(index, delegation)
    }

    /// A worker reported itself blocked (S6): the delegation becomes
    /// `Blocked` with the worker's handoff as its result. Reporting blocked
    /// again replaces the card's result and makes the new report sendable.
    /// Only implementation delegations block.
    pub fn block_delegation(
        &mut self,
        delegation_id: &str,
        result: DelegationResult,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "block delegation in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        update_delegation_result(
            &mut delegation,
            DelegationStatus::Blocked,
            result,
            timestamp,
        )
        .map_err(|error| TaskStoreError::new(OPERATION, &self.path, error))?;
        self.commit_delegation(index, delegation)
    }

    /// The task session that carries out an implementation delegation
    /// started (S6): it is recorded on the child, and a requested or
    /// interrupted delegation becomes `Running`. A worker relaunched after
    /// its tab was closed attaches its new session the same way.
    pub fn attach_worker_session(
        &mut self,
        delegation_id: &str,
        task_session_id: &str,
        conversation: Option<HarnessConversationRef>,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "attach a worker session in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        let DelegationChild::TaskSession {
            task_id,
            task_session_id: session_slot,
            conversation: conversation_slot,
            ..
        } = &mut delegation.child
        else {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                format!("delegation {delegation_id} has no task-session worker"),
            ));
        };
        let session = self
            .get(task_id)
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|session| session.task_session_id == task_session_id)
            })
            .ok_or_else(|| {
                TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!("task {task_id} has no session {task_session_id}"),
                )
            })?;
        if session_slot.as_deref() != Some(task_session_id)
            || delegation.time_limit_deadline_unix_ms.is_none()
        {
            let start = if session_slot.as_deref() == Some(task_session_id) {
                session.created_at.as_str()
            } else {
                timestamp
            };
            delegation.time_limit_deadline_unix_ms = delegation
                .options
                .time_limit_minutes
                .map(|minutes| worker_deadline(start, minutes))
                .transpose()
                .map_err(|detail| TaskStoreError::new(OPERATION, &self.path, detail))?;
        }
        if session_slot.as_deref() != Some(task_session_id) {
            delegation.acp_close_deadline_unix_ms = None;
        }
        *session_slot = Some(task_session_id.to_string());
        *conversation_slot = conversation;
        if matches!(
            delegation.status,
            DelegationStatus::Requested | DelegationStatus::Interrupted
        ) {
            delegation.status = DelegationStatus::Running;
        }
        delegation.updated_at = timestamp.to_string();
        self.commit_delegation(index, delegation)
    }

    /// The guard cannot execute its provider until this publication succeeds.
    pub(crate) fn publish_guarded_worker(
        &mut self,
        task_id: &str,
        session: TaskSessionRecord,
        delegation_id: Option<&str>,
        previous: Option<&str>,
        timestamp: &str,
    ) -> Result<Option<String>, TaskStoreError> {
        const OPERATION: &str = "publish guarded worker in";
        let error = |detail| TaskStoreError::new(OPERATION, &self.path, detail);
        let mut candidate = self.document.as_ref().clone();
        let (task_index, task) = candidate
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, task)| task.task_id == task_id)
            .ok_or_else(|| error(format!("task {task_id} does not exist")))?;
        let launches_agent = session.harness.is_some() || session.conversation.is_some();
        let session_id = session.task_session_id.clone();
        if task
            .sessions
            .iter()
            .any(|session| session.task_session_id == session_id && session.worker.is_some())
        {
            return Err(error(format!(
                "task {task_id} already has worker session {session_id}"
            )));
        }
        let mut delegation_row = None;
        let delegation_id = if let Some(previous) = previous {
            let old = self.delegation(previous)
                .filter(|d| d.status == DelegationStatus::Interrupted && matches!(
                    &d.child, DelegationChild::TaskSession { task_id: prior, .. } if prior == task_id
                ))
                .ok_or_else(|| error(format!("unknown interrupted worker round {previous}")))?;
            let mut child = old.child.clone();
            let DelegationChild::TaskSession {
                task_session_id,
                conversation,
                ..
            } = &mut child
            else {
                unreachable!("matched task-session delegation")
            };
            *task_session_id = Some(session_id.clone());
            *conversation = session.conversation.clone();
            let mut delegation = Delegation::new_requested(
                NewDelegation {
                    kind: old.kind,
                    parent: old.parent.clone(),
                    child,
                    brief: old.brief.clone(),
                    target: old.target.clone(),
                    previous: Some(previous.into()),
                    options: old.options.clone(),
                },
                timestamp,
            );
            delegation.status = DelegationStatus::Running;
            delegation.time_limit_deadline_unix_ms = delegation
                .options
                .time_limit_minutes
                .map(|minutes| worker_deadline(timestamp, minutes))
                .transpose()
                .map_err(error)?;
            let new_id = delegation.delegation_id.clone();
            delegation_row = Some(candidate.delegations.len());
            candidate.delegations.push(delegation);
            Some(new_id)
        } else if let Some(id) = delegation_id {
            let (index, mut delegation) = self.delegation_for_update(OPERATION, id)?;
            let DelegationChild::TaskSession {
                task_id: child,
                task_session_id,
                conversation,
                ..
            } = &mut delegation.child
            else {
                return Err(error(format!("delegation {id} has no task-session worker")));
            };
            let previous_live = task_session_id.as_deref().is_some_and(|id| {
                task.sessions.iter().any(|session| {
                    session.task_session_id == id
                        && session
                            .worker
                            .as_ref()
                            .is_some_and(|worker| worker.exit.is_none())
                })
            });
            if child != task_id
                || previous_live
                || delegation.result.is_some()
                || !delegation.status.accepts_completion()
            {
                return Err(error(format!(
                    "delegation {id} is no longer waiting to start task {task_id}"
                )));
            }
            *task_session_id = Some(session_id.clone());
            *conversation = session.conversation.clone();
            delegation.status = DelegationStatus::Running;
            delegation.acp_close_deadline_unix_ms = None;
            delegation.time_limit_deadline_unix_ms = delegation
                .options
                .time_limit_minutes
                .map(|minutes| worker_deadline(timestamp, minutes))
                .transpose()
                .map_err(error)?;
            delegation.updated_at = timestamp.to_string();
            candidate.delegations[index] = delegation;
            delegation_row = Some(index);
            Some(id.to_string())
        } else {
            None
        };
        update_task_session(task, session, timestamp);
        if launches_agent {
            if task.worktree.state == TaskWorktreeState::Ready
                && matches!(
                    task.lifecycle,
                    TaskLifecycle::Draft | TaskLifecycle::Preparing
                )
            {
                task.lifecycle = TaskLifecycle::Ready;
            }
            update_task_lifecycle(task, TaskLifecycle::Running, None, timestamp).map_err(error)?;
            if let Some(active) = task.attempts.iter_mut().find(|attempt| {
                Some(attempt.attempt_id.as_str()) == task.active_attempt_id.as_deref()
            }) {
                active.session_ref.get_or_insert(session_id);
            }
        }
        self.commit_candidate(candidate, &[task_index], delegation_row.as_slice())?;
        Ok(delegation_id)
    }

    /// The guard's proof and the task outcome publish together. The caller
    /// keeps the receipt until this succeeds, so a failed write is retryable.
    #[cfg(any(feature = "agent-host", test))]
    pub(crate) fn record_guarded_exit(
        &mut self,
        task_id: &str,
        receipt: &WorkerExitReceipt,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "commit guarded worker exit in";
        let error = |detail| TaskStoreError::new(OPERATION, &self.path, detail);
        if !receipt.disposition.proves_drain() || receipt.tracking_failed {
            return Err(error("worker receipt has no drain proof".into()));
        }
        if self
            .get(task_id)
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|session| receipt.matches(session))
            })
            .and_then(|session| session.worker.as_ref())
            .is_some_and(|worker| worker.exit.is_some())
        {
            return Ok(());
        }
        let mut candidate = self.document.as_ref().clone();
        let (task_index, task) = candidate
            .tasks
            .iter_mut()
            .enumerate()
            .find(|(_, task)| task.task_id == task_id)
            .ok_or_else(|| error(format!("task {task_id} does not exist")))?;
        if !task.sessions.iter().any(|session| receipt.matches(session)) {
            return Err(error(format!(
                "worker receipt does not match task {task_id} session {}",
                receipt.session_id
            )));
        }
        let delegation =
            candidate
                .delegations
                .iter_mut()
                .enumerate()
                .rev()
                .find(|(_, delegation)| {
                    matches!(&delegation.child, DelegationChild::TaskSession {
                task_id: child, task_session_id: Some(id), ..
            } if child == task_id && id == &receipt.session_id)
                });
        let delegation_row = delegation.as_ref().map(|(row, _)| *row);
        worker_recovery::resolve_worker(
            task,
            Some(&receipt.session_id),
            delegation.map(|(_, record)| record),
            worker_recovery::WorkerResolution::Drained(receipt.disposition),
            timestamp,
        );
        self.commit_candidate(candidate, &[task_index], delegation_row.as_slice())
    }

    /// Implementation delegations still open on `task_id` (a worker may
    /// still report: requested, running, interrupted or blocked), newest
    /// first.
    pub fn open_worker_delegations(&self, task_id: &str) -> Vec<&Delegation> {
        #[cfg(test)]
        WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.set(rows.get() + self.delegations().len()));
        self.document
            .delegations
            .iter()
            .rev()
            .filter(|delegation| open_worker_delegation(delegation))
            .filter(|delegation| {
                matches!(
                    &delegation.child,
                    DelegationChild::TaskSession { task_id: child, .. } if child == task_id
                )
            })
            .collect()
    }

    /// Resolve the newest eligible model choice for each restored queue entry.
    pub(crate) fn queued_worker_choices<'a>(
        &self,
        requests: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Vec<bool> {
        let mut requested: HashMap<_, _> = requests
            .into_iter()
            .enumerate()
            .map(|(index, key)| (key, index))
            .collect();
        let mut choices = vec![false; requested.len()];
        if requested.is_empty() {
            return choices;
        }
        for delegation in self.document.delegations.iter().rev() {
            #[cfg(test)]
            WORKER_DELEGATION_ROWS_SCANNED.with(|rows| rows.set(rows.get() + 1));
            let DelegationChild::TaskSession {
                task_id,
                preset_name: Some(preset),
                ..
            } = &delegation.child
            else {
                continue;
            };
            if !open_worker_delegation(delegation) {
                continue;
            }
            if let Some(index) = requested.remove(&(task_id.as_str(), preset.as_str())) {
                choices[index] =
                    delegation.result.is_none() && delegation.options.user_model_choice;
                if requested.is_empty() {
                    break;
                }
            }
        }
        choices
    }

    pub fn worker_requiring_recovery(&self, task_id: &str) -> Option<&Delegation> {
        self.delegations().iter().find(|delegation| {
            delegation.worker_recovery_required
                && matches!(&delegation.child, DelegationChild::TaskSession { task_id: child, .. }
                    if child == task_id)
        })
    }

    /// Persisted finality for the agent's authenticated worker session,
    /// including sessions that have no delegation.
    pub fn worker_session_report(&self, task_id: &str, session_id: &str) -> Option<&WorkerReport> {
        self.get(task_id)?
            .sessions
            .iter()
            .find(|session| session.task_session_id == session_id)?
            .worker
            .as_ref()?
            .report
            .as_ref()
    }

    /// Match the session, not the whole task: user-opened siblings restore.
    /// Cancelled means Stop tracking, so its terminal stays user-owned.
    pub fn worker_session_is_final(&self, task_id: &str, session_id: Option<&str>) -> bool {
        let Some(session_id) = session_id else {
            return false;
        };
        if self
            .get(task_id)
            .and_then(|task| {
                task.sessions
                    .iter()
                    .find(|session| session.task_session_id == session_id)
            })
            .and_then(|session| session.worker.as_ref())
            .is_some_and(|worker| worker.report.is_some() || worker.exit.is_some())
        {
            return true;
        }
        self.document.delegations.iter().rev().find(|delegation| {
            #[cfg(test)]
            WORKER_FINALITY_ROWS_SCANNED.with(|rows| rows.set(rows.get() + 1));
            matches!(&delegation.child, DelegationChild::TaskSession { task_id: child, task_session_id, .. }
                if child == task_id && task_session_id.as_deref() == Some(session_id))
        }).is_some_and(|delegation| matches!(delegation.status, DelegationStatus::Completed | DelegationStatus::Failed { .. }))
    }

    pub fn task_worktree_missing(&self, task_id: &str) -> bool {
        self.get(task_id).is_some_and(|task| {
            task.executor == ExecutorTarget::Local
                && task
                    .worktree
                    .path
                    .as_ref()
                    .is_some_and(|path| !path.is_dir())
        })
    }

    pub fn pending_agent_deliveries(&self) -> &[AgentDelivery] {
        &self.document.agent_outbox
    }

    pub fn agent_delivery_for(&self, delegation_id: &str) -> Option<&AgentDelivery> {
        self.document
            .agent_outbox
            .iter()
            .find(|delivery| delivery.delegation_ids.iter().any(|id| id == delegation_id))
    }

    /// Publish only after the entire reservation is on disk. A failed write
    /// leaves both the current document and the previous file unchanged.
    pub fn reserve_agent_delivery(
        &mut self,
        delivery: AgentDelivery,
    ) -> Result<(), TaskStoreError> {
        let mut candidate = self.document.as_ref().clone();
        candidate.agent_outbox.push(delivery);
        self.commit_candidate(candidate, &[], &[])
    }

    /// Terminal receipts and reservation removal share one atomic write.
    /// On failure the original outbox row remains replayable with its old ID.
    pub fn finish_agent_delivery(
        &mut self,
        id: &str,
        accepted: bool,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        let mut candidate = self.document.as_ref().clone();
        let index = candidate
            .agent_outbox
            .iter()
            .position(|delivery| delivery.id == id)
            .ok_or_else(|| {
                TaskStoreError::new(
                    "finish agent delivery in",
                    &self.path,
                    "unknown delivery id",
                )
            })?;
        let delivery = candidate.agent_outbox.remove(index);
        let mut changed = Vec::new();
        if accepted {
            for id in delivery.delegation_ids {
                let (row, delegation) = candidate
                    .delegations
                    .iter_mut()
                    .enumerate()
                    .find(|(_, delegation)| delegation.delegation_id == id)
                    .ok_or_else(|| {
                        TaskStoreError::new(
                            "finish agent delivery in",
                            &self.path,
                            "missing reserved delegation",
                        )
                    })?;
                delegation.delivered = true;
                if delegation.has_result() {
                    delegation.delivered_at = Some(timestamp.to_string());
                }
                delegation.updated_at = timestamp.to_string();
                changed.push(row);
            }
        }
        self.commit_candidate(candidate, &[], &changed)
    }

    /// Marks an accepted batch in memory, then persists it atomically. A write
    /// failure leaves the receipt in memory for retry without another prompt.
    pub fn mark_delegations_delivered(
        &mut self,
        delegation_ids: &[String],
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "mark delegations delivered in";
        let mut candidate = self.document.as_ref().clone();
        let mut changed = Vec::with_capacity(delegation_ids.len());
        for id in delegation_ids {
            let (row, delegation) = candidate
                .delegations
                .iter_mut()
                .enumerate()
                .find(|(_, delegation)| delegation.delegation_id == *id)
                .ok_or_else(|| {
                    TaskStoreError::new(
                        OPERATION,
                        &self.path,
                        format!("delegation {id} does not exist"),
                    )
                })?;
            if delegation.is_delivered() {
                return Err(TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!(
                        "delegation {id} was already delivered at {}",
                        delegation
                            .delivered_at
                            .as_deref()
                            .unwrap_or("an earlier delivery")
                    ),
                ));
            }
            if !delegation.is_sendable() {
                return Err(TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!(
                        "delegation {id} is {}, not a final outcome",
                        delegation.status.label()
                    ),
                ));
            }
            delegation.delivered = true;
            if delegation.has_result() {
                delegation.delivered_at = Some(timestamp.to_string());
            }
            delegation.updated_at = timestamp.to_string();
            changed.push(row);
        }
        validate_document(&candidate)
            .map_err(|detail| TaskStoreError::new("validate", &self.path, detail))?;
        self.document = Arc::new(candidate);
        if self.commit_observer.is_some() {
            self.pending_delivery_rows.extend(changed);
        }
        self.revision = next_revision();
        self.delivery_ack_pending = true;
        self.retry_delivery_acknowledgements()
    }

    pub fn retry_delivery_acknowledgements(&mut self) -> Result<(), TaskStoreError> {
        if self.delivery_ack_pending {
            self.write_document(&self.document)?;
            self.delivery_ack_pending = false;
            self.publish_commit(&[], &[]);
        }
        Ok(())
    }

    pub fn mark_delegation_delivered(
        &mut self,
        delegation_id: &str,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        self.mark_delegations_delivered(&[delegation_id.to_string()], timestamp)
    }

    pub fn cancel_delegation(
        &mut self,
        delegation_id: &str,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        self.set_delegation_status(delegation_id, DelegationStatus::Cancelled, timestamp)
    }

    /// A Codex run started: the delegation becomes `Running` and records the
    /// run's thread id. Only `Requested` delegations with a Codex child start.
    pub fn mark_delegation_started(
        &mut self,
        delegation_id: &str,
        thread_id: &str,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "mark delegation started in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        if delegation.status != DelegationStatus::Requested {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                format!(
                    "delegation {delegation_id} is {}, not requested",
                    delegation.status.label()
                ),
            ));
        }
        match &mut delegation.child {
            DelegationChild::CodexReview {
                thread_id: slot, ..
            }
            | DelegationChild::CodexConsult {
                thread_id: slot, ..
            } => {
                *slot = Some(thread_id.to_string());
            }
            other => {
                return Err(TaskStoreError::new(
                    OPERATION,
                    &self.path,
                    format!("delegation {delegation_id} has no Codex run ({other:?})"),
                ));
            }
        }
        delegation.status = DelegationStatus::Running;
        delegation.updated_at = timestamp.to_string();
        self.commit_delegation(index, delegation)
    }

    /// The human dismissed a finished delegation's card. Dismissing twice is
    /// a no-op that keeps the first time; an active delegation must be
    /// cancelled first.
    pub fn dismiss_delegation(
        &mut self,
        delegation_id: &str,
        timestamp: &str,
    ) -> Result<(), TaskStoreError> {
        const OPERATION: &str = "dismiss delegation in";
        let (index, mut delegation) = self.delegation_for_update(OPERATION, delegation_id)?;
        if delegation.status.is_active() {
            return Err(TaskStoreError::new(
                OPERATION,
                &self.path,
                format!(
                    "delegation {delegation_id} is still {}; cancel it first",
                    delegation.status.label()
                ),
            ));
        }
        if delegation.dismissed_at.is_some() {
            return Ok(());
        }
        delegation.dismissed_at = Some(timestamp.to_string());
        delegation.updated_at = timestamp.to_string();
        self.commit_delegation(index, delegation)
    }

    fn delegation_for_update(
        &self,
        operation: &'static str,
        delegation_id: &str,
    ) -> Result<(usize, Delegation), TaskStoreError> {
        self.document
            .delegations
            .iter()
            .position(|delegation| delegation.delegation_id == delegation_id)
            .map(|index| (index, self.document.delegations[index].clone()))
            .ok_or_else(|| {
                TaskStoreError::new(
                    operation,
                    &self.path,
                    format!("delegation {delegation_id} does not exist"),
                )
            })
    }

    fn commit_delegation(
        &mut self,
        index: usize,
        delegation: Delegation,
    ) -> Result<(), TaskStoreError> {
        let mut candidate = self.document.as_ref().clone();
        candidate.delegations[index] = delegation;
        self.commit_candidate(candidate, &[], &[index])
    }

    fn commit_candidate(
        &mut self,
        candidate: TaskStoreDocument,
        tasks: &[usize],
        delegations: &[usize],
    ) -> Result<(), TaskStoreError> {
        validate_document(&candidate)
            .map_err(|detail| TaskStoreError::new("validate", &self.path, detail))?;
        self.write_document(&candidate)?;
        self.document = Arc::new(candidate);
        self.revision = next_revision();
        self.delivery_ack_pending = false;
        self.publish_commit(tasks, delegations);
        Ok(())
    }

    #[cfg(not(any(feature = "agent-host", test)))]
    fn write_document(&self, _: &TaskStoreDocument) -> Result<(), TaskStoreError> {
        Err(TaskStoreError::new(
            "write",
            &self.path,
            "task snapshot is read-only",
        ))
    }

    #[cfg(any(feature = "agent-host", test))]
    fn write_document(&self, document: &TaskStoreDocument) -> Result<(), TaskStoreError> {
        self.write_document_with(document, replace_file_atomically)
    }

    #[cfg(any(feature = "agent-host", test))]
    fn write_document_with<F>(
        &self,
        document: &TaskStoreDocument,
        replace: F,
    ) -> Result<(), TaskStoreError>
    where
        F: FnOnce(&Path, &Path) -> io::Result<()>,
    {
        if self.read_only {
            return Err(TaskStoreError::new(
                "write",
                &self.path,
                "task snapshot is read-only",
            ));
        }
        #[cfg(test)]
        self.write_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut encoded = serde_json::to_vec_pretty(document)
            .map_err(|error| TaskStoreError::new("serialize", &self.path, error.to_string()))?;
        encoded.push(b'\n');
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|error| {
            TaskStoreError::new("create parent directory for", &self.path, error.to_string())
        })?;
        let destination_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(TASKS_FILE_NAME);
        let temporary_path = parent.join(format!(
            ".{destination_name}.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let write_result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            replace(&temporary_path, &self.path)
        })();
        if let Err(error) = write_result {
            let detail = cleanup_temporary_file(&temporary_path, error.to_string());
            return Err(TaskStoreError::new("atomically write", &self.path, detail));
        }
        Ok(())
    }
}

fn update_task_session(task: &mut TaskRecord, mut session: TaskSessionRecord, timestamp: &str) {
    if session.harness.is_some() {
        task.harness = session.harness.clone();
    }
    if let Some(existing) = task
        .sessions
        .iter_mut()
        .find(|existing| existing.task_session_id == session.task_session_id)
    {
        if session.worker.is_none() {
            session.worker = existing.worker.take();
        }
        let mut extra = std::mem::take(&mut existing.extra);
        extra.append(&mut session.extra);
        session.extra = extra;
        *existing = session;
    } else {
        task.sessions.push(session);
    }
    let starts = task
        .sessions
        .iter()
        .map(|session| session.created_at.as_str());
    let progress = task.progress.get_or_insert_with(TaskProgress::default);
    progress.last_activity_at =
        clamp_activity_to_session_start(progress.last_activity_at.as_deref(), starts);
    task.updated_at = timestamp.to_string();
}

fn update_task_lifecycle(
    task: &mut TaskRecord,
    target: TaskLifecycle,
    last_error: Option<String>,
    timestamp: &str,
) -> Result<(), String> {
    let current = task.lifecycle;
    if current == target && last_error.is_none() {
        return Ok(());
    }
    let direct = current.can_transition_to(target);
    let current_is_outcome = matches!(
        current,
        TaskLifecycle::Completed
            | TaskLifecycle::Failed
            | TaskLifecycle::Stopped
            | TaskLifecycle::Interrupted
    );
    let via_running = (target.is_active() || !current_is_outcome)
        && current.can_transition_to(TaskLifecycle::Running)
        && TaskLifecycle::Running.can_transition_to(target);
    if !(direct || via_running) {
        return Err(format!(
            "task {} session signal cannot transition {current:?} to {target:?}",
            task.task_id
        ));
    }
    task.lifecycle = target;
    if let Some(state) = AttemptState::for_lifecycle(target) {
        let active_index = task.attempts.iter().position(|item| item.state.is_active());
        match (state.is_active(), active_index) {
            (true, Some(existing)) => {
                task.attempts[existing].state = state;
            }
            (true, None) => {
                let attempt_id = uuid::Uuid::new_v4().simple().to_string();
                task.attempts.push(TaskExecutionAttempt {
                    attempt_id: attempt_id.clone(),
                    executor: task.executor.clone(),
                    harness: task.harness.clone(),
                    state,
                    started_at: timestamp.to_string(),
                    ended_at: None,
                    extra: Default::default(),
                    session_ref: None,
                    failure: None,
                });
                task.active_attempt_id = Some(attempt_id);
            }
            (false, Some(existing)) => {
                let attempt = &mut task.attempts[existing];
                attempt.state = state;
                attempt.ended_at = Some(timestamp.to_string());
                if state == AttemptState::Failed {
                    attempt.failure = last_error.clone();
                }
                task.active_attempt_id = None;
            }
            (false, None) if current != target => {
                // The hop case: the run happened unobserved and is already
                // over. Record it as an attempt that started and ended at
                // the moment we learned about it.
                task.attempts.push(TaskExecutionAttempt {
                    attempt_id: uuid::Uuid::new_v4().simple().to_string(),
                    executor: task.executor.clone(),
                    harness: task.harness.clone(),
                    state,
                    started_at: timestamp.to_string(),
                    ended_at: Some(timestamp.to_string()),
                    extra: Default::default(),
                    session_ref: None,
                    failure: (state == AttemptState::Failed)
                        .then(|| last_error.clone())
                        .flatten(),
                });
            }
            (false, None) => {}
        }
    } else if let Some(existing) = task.attempts.iter().position(|item| item.state.is_active()) {
        // A between-runs target (Ready via queue cancel) closes the
        // attempt that never got to run.
        let attempt = &mut task.attempts[existing];
        attempt.state = AttemptState::Stopped;
        attempt.ended_at = Some(timestamp.to_string());
        task.active_attempt_id = None;
    }
    let has_new_detail = last_error.is_some();
    if let Some(detail) = last_error {
        task.last_error = Some(detail);
    }
    if target == TaskLifecycle::Failed {
        task.attention = TaskAttention::raised(
            TaskAttentionReason::ExecutionFailed,
            &task.attention,
            timestamp,
        );
    } else if target == TaskLifecycle::Completed && current != target {
        // Completion is attention until the task is visited — the visit
        // (not a glance at the rail) acknowledges it. The current==target
        // guard keeps a repeated completion signal from re-marking a task
        // the user already read.
        task.attention = TaskAttention::raised(
            TaskAttentionReason::CompletedUnread,
            &task.attention,
            timestamp,
        );
    } else if target.is_active() {
        // The task is observably running again, so any failure/outcome
        // attention from a previous attempt is superseded — otherwise the
        // rail keeps shouting "Failed" over a healthy resumed session.
        // The old detail stays recorded on the closed attempt's `failure`.
        task.attention = TaskAttention::default();
        if !has_new_detail {
            task.last_error = None;
        }
    }
    task.updated_at = timestamp.to_string();
    Ok(())
}

#[cfg(any(feature = "agent-host", test))]
pub use crate::atomic_file::replace_file_atomically;

#[cfg(any(feature = "agent-host", test))]
fn cleanup_temporary_file(path: &Path, primary_error: String) -> String {
    match fs::remove_file(path) {
        Ok(()) => primary_error,
        Err(error) if error.kind() == io::ErrorKind::NotFound => primary_error,
        Err(error) => format!(
            "{primary_error}; also failed to remove temporary file {}: {error}",
            path.display()
        ),
    }
}

fn update_delegation_result(
    delegation: &mut Delegation,
    status: DelegationStatus,
    result: DelegationResult,
    timestamp: &str,
) -> Result<(), String> {
    let id = &delegation.delegation_id;
    if status == DelegationStatus::Blocked && delegation.kind != DelegationKind::Implement {
        return Err(format!(
            "delegation {id} is a {}, and only workers report blocked",
            delegation.kind.label()
        ));
    }
    if !delegation.status.accepts_completion() {
        return Err(format!(
            "delegation {id} is already {}",
            delegation.status.label()
        ));
    }
    if status == DelegationStatus::Blocked || delegation.status == DelegationStatus::Blocked {
        delegation.dismissed_at = None;
    }
    delegation.delivered = false;
    delegation.delivered_at = None;
    delegation.worker_recovery_required = false;
    delegation.status = status;
    delegation.result = Some(result);
    delegation.updated_at = timestamp.to_string();
    Ok(())
}

fn reconcile_legacy_delegations(document: &mut TaskStoreDocument, timestamp: &str) -> usize {
    let tasks: HashSet<&str> = document
        .tasks
        .iter()
        .map(|task| task.task_id.as_str())
        .collect();
    let mut interrupted = 0;
    for delegation in &mut document.delegations {
        // A worker lives in a task tab, which a restart restores (or the
        // launch queue starts later): it may still be going and report
        // `done`, so its delegation stays as it was. Only GitTerm-owned
        // runs (Codex reviews and consults) die with the app.
        let worker_survives = matches!(
            &delegation.child,
            DelegationChild::TaskSession { task_id, .. } if tasks.contains(task_id.as_str())
        );
        if delegation.status.is_active() && !worker_survives {
            delegation.status = DelegationStatus::Interrupted;
            delegation.updated_at = timestamp.to_string();
            interrupted += 1;
        }
    }
    interrupted
}

fn validate_delegation(delegation: &Delegation) -> Result<(), String> {
    let id = delegation.delegation_id.as_str();
    if id.trim().is_empty() {
        return Err("delegation id is empty".to_string());
    }
    for (label, value) in [
        ("parent session uid", delegation.parent.session_uid.as_str()),
        ("parent workspace", delegation.parent.workspace.as_str()),
        ("brief", delegation.brief.as_str()),
        ("created_at timestamp", delegation.created_at.as_str()),
        ("updated_at timestamp", delegation.updated_at.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(format!("delegation {id} has an empty {label}"));
        }
    }
    if delegation.parent.cwd.as_os_str().is_empty() {
        return Err(format!("delegation {id} has an empty parent cwd"));
    }
    let child_matches_kind = match (&delegation.kind, &delegation.child) {
        (
            DelegationKind::Review,
            DelegationChild::CodexReview { .. } | DelegationChild::ClaudeSubagent { .. },
        ) => true,
        (
            DelegationKind::Consult,
            DelegationChild::CodexConsult { .. } | DelegationChild::ClaudeSubagent { .. },
        ) => true,
        (DelegationKind::Implement, DelegationChild::TaskSession { task_id, .. }) => {
            !task_id.trim().is_empty()
        }
        _ => false,
    };
    if !child_matches_kind {
        return Err(format!(
            "delegation {id} has a {:?} child that does not fit a {:?} delegation",
            delegation.child, delegation.kind
        ));
    }
    if delegation.target.is_some() && delegation.kind != DelegationKind::Review {
        return Err(format!(
            "delegation {id} has a review target but is not a review"
        ));
    }
    if delegation.previous.as_deref() == Some(id) {
        return Err(format!("delegation {id} names itself as previous"));
    }
    if let Some(next) = &delegation.superseded_by {
        if next.trim().is_empty()
            || next == id
            || delegation.status != DelegationStatus::Completed
            || delegation.kind != DelegationKind::Implement
        {
            return Err(format!("delegation {id} has invalid supersession {next:?}"));
        }
    }
    if let DelegationStatus::Failed { message } = &delegation.status {
        if message.trim().is_empty() {
            return Err(format!("delegation {id} failed without a message"));
        }
    }
    match (&delegation.status, &delegation.result) {
        (DelegationStatus::Completed | DelegationStatus::Blocked, None) => {
            return Err(format!(
                "delegation {id} is {} without a result",
                delegation.status.label()
            ));
        }
        (DelegationStatus::Blocked, Some(_)) if delegation.kind != DelegationKind::Implement => {
            return Err(format!("delegation {id} is blocked but only workers block"));
        }
        (DelegationStatus::Completed | DelegationStatus::Blocked, Some(result)) => {
            validate_delegation_result(delegation, result)?
        }
        (DelegationStatus::Failed { .. } | DelegationStatus::Interrupted, Some(result))
            if matches!(delegation.child, DelegationChild::TaskSession { .. }) =>
        {
            validate_delegation_result(delegation, result)?
        }
        (_, Some(_)) => {
            return Err(format!(
                "delegation {id} has a result but is {}",
                delegation.status.label()
            ));
        }
        (_, None) => {}
    }
    if delegation.dismissed_at.is_some() && delegation.status.is_active() {
        return Err(format!(
            "delegation {id} is dismissed but still {}",
            delegation.status.label()
        ));
    }
    if delegation.delivered && !delegation.is_sendable() {
        return Err(format!(
            "delegation {id} is marked delivered but is {}",
            delegation.status.label()
        ));
    }
    if delegation.delivered_at.is_some() && !delegation.has_result() {
        return Err(format!(
            "delegation {id} is marked delivered but is {}",
            delegation.status.label()
        ));
    }
    Ok(())
}

fn validate_delegation_result(
    delegation: &Delegation,
    result: &DelegationResult,
) -> Result<(), String> {
    let id = delegation.delegation_id.as_str();
    match delegation.kind {
        DelegationKind::Review if result.findings.is_none() => {
            return Err(format!("review delegation {id} completed without findings"));
        }
        DelegationKind::Implement if result.handoff.is_none() => {
            return Err(format!(
                "implement delegation {id} completed without a handoff"
            ));
        }
        DelegationKind::Consult if result.handoff.is_none() => {
            return Err(format!(
                "consult delegation {id} completed without a handoff"
            ));
        }
        _ => {}
    }
    if let Some(handoff) = &result.handoff {
        if handoff.summary.trim().is_empty() {
            return Err(format!("delegation {id} handoff summary is empty"));
        }
    }
    if let Some(findings) = &result.findings {
        let mut finding_ids = HashSet::new();
        for finding in &findings.findings {
            if !finding_ids.insert(finding.id.as_str()) {
                return Err(format!(
                    "delegation {id} has duplicate finding id {}",
                    finding.id
                ));
            }
        }
    }
    Ok(())
}

fn validate_document(document: &TaskStoreDocument) -> Result<(), String> {
    if document.schema_version != TASK_STORE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported schema version {}; expected {}",
            document.schema_version, TASK_STORE_SCHEMA_VERSION
        ));
    }
    let mut task_ids = HashSet::new();
    for task in &document.tasks {
        validate_task(task)?;
        if !task_ids.insert(task.task_id.as_str()) {
            return Err(format!("duplicate task id {}", task.task_id));
        }
    }
    let mut delegation_ids = HashSet::new();
    for delegation in &document.delegations {
        validate_delegation(delegation)?;
        if !delegation_ids.insert(delegation.delegation_id.as_str()) {
            return Err(format!(
                "duplicate delegation id {}",
                delegation.delegation_id
            ));
        }
    }
    let mut delivery_ids = HashSet::new();
    let mut reserved_ids = HashSet::new();
    for delivery in &document.agent_outbox {
        let recipient = &delivery.recipient;
        if uuid::Uuid::parse_str(&delivery.id).is_err()
            || !delivery_ids.insert(&delivery.id)
            || !crate::session::valid_task_host_uid(&recipient.session_uid)
            || recipient.agent_chat_id.trim().is_empty()
            || recipient.workspace.trim().is_empty()
            || !recipient.cwd.is_absolute()
            || recipient
                .claude_session_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            || delivery.prompt.trim().is_empty()
            || delivery.prompt.len() > crate::delegations::MAX_SEND_BYTES
            || delivery.delegation_ids.is_empty()
        {
            return Err("invalid agent outbox identity, prompt or result IDs".into());
        }
        for id in &delivery.delegation_ids {
            if !reserved_ids.insert(id) {
                return Err(format!("duplicate agent outbox reservation for {id}"));
            }
            let delegation = document
                .delegations
                .iter()
                .find(|delegation| delegation.delegation_id == *id)
                .ok_or_else(|| format!("agent outbox references missing delegation {id}"))?;
            let parent = &delegation.parent;
            if !delegation.is_sendable()
                || delegation.is_delivered()
                || parent.session_uid != recipient.session_uid
                || parent.workspace != recipient.workspace
                || parent.cwd != recipient.cwd
                || parent
                    .chat_session_id
                    .as_ref()
                    .is_some_and(|id| Some(id) != recipient.claude_session_id.as_ref())
            {
                return Err(format!(
                    "agent outbox recipient or outcome differs for {id}"
                ));
            }
        }
    }
    Ok(())
}

fn worker_deadline(timestamp: &str, minutes: u32) -> Result<i64, String> {
    let start = chrono::DateTime::parse_from_rfc3339(timestamp)
        .map_err(|error| format!("invalid worker start timestamp {timestamp:?}: {error}"))?;
    start
        .timestamp_millis()
        .checked_add(i64::from(minutes) * 60_000)
        .ok_or_else(|| {
            format!("worker deadline overflows for start {timestamp:?} and limit {minutes}")
        })
}

#[cfg(test)]
#[path = "../../../../src/tasks/store_tests.rs"]
mod tests;
