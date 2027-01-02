//! Codex delegations requested from a chat tab (TRU-142 slices S3b, S4, S5).
//!
//! The pure rules behind the delegation tools and the chat card: turning a
//! request into a `NewDelegation` for the calling tab, which queued runs may
//! start under the concurrency cap, the records `delegation_get` and
//! `delegation_list` return, the bounded "Send to Claude" message, and the
//! hold-until-the-turn-ends rule. The Iced app (and the headless smoke
//! example) own the store and the runner tasks; this module owns no state.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::chat::history::DELIVERY_FOOTER_PREFIX;
pub(crate) use crate::chat::history::DELIVERY_SOURCE_LINE;
pub use crate::chat::history::{
    anchor_payload, delivery_card, history_anchor_positions, is_delivery_message,
};

#[cfg(test)]
use crate::chat::types::{HarnessEvent, ItemKind};
use crate::codex_runner::{describe_target, CodexRun, CodexRunKind};
use crate::delegation_request::WorkerTargetRequest;
use crate::delegation_request::{
    ConsultDelegationRequest, HandoffStatus, ReviewDelegationRequest, ReviewTargetKind,
};
#[cfg(feature = "agent-host")]
use crate::git_status::git_command;
#[cfg(test)]
use crate::harness::transcript::{TimedEntry, TranscriptEntry};
use crate::review_request::{is_commit_sha, is_model_name, is_safe_ref};
use crate::tasks::{
    Delegation, DelegationChild, DelegationKind, DelegationParent, DelegationResult,
    DelegationRunOptions, DelegationStatus, NewDelegation, ReviewSeverity, ReviewTarget,
    ReviewTargetMode, ReviewVerdict, TaskHandoff, TaskLifecycle, TaskRecord, TaskStore,
};
use crate::workers::{ReasoningEffort, WorkerChoice};

/// Directory under the GitTerm config root holding each run's JSONL log
/// (`<id>.jsonl`) and Codex's final message (`<id>.last.md`).
pub const DELEGATIONS_DIR: &str = "delegations";
/// Upper bound of the message "Send to Claude" submits.
pub const MAX_SEND_BYTES: usize = 8 * 1024;
const MAX_DELIVERY_CONTENT_BYTES: usize = MAX_SEND_BYTES - DELIVERY_SOURCE_LINE.len() - 1;
const MAX_BRIEF_CHARS: usize = 20_000;
const MAX_FOCUS_CHARS: usize = 2_000;
const FINDING_BODY_CHARS: usize = 400;
const LIST_SUMMARY_CHARS: usize = 300;
const STATUS_FILTERS: [&str; 7] = [
    "requested",
    "running",
    "completed",
    "blocked",
    "failed",
    "interrupted",
    "cancelled",
];
const PROGRESS_LINE_CHARS: usize = 200;
/// The longest `time_limit_minutes` GitTerm takes: a day.
pub const MAX_TIME_LIMIT_MINUTES: u32 = 24 * 60;
const MAX_ADD_DIRS: usize = 16;

/// The tab a delegation request came from, as the app resolved it from the
/// caller identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerTab {
    pub session_uid: String,
    pub chat_session_id: Option<String>,
    pub workspace: String,
    /// The tab's checkout; Codex runs here unless the request names
    /// another checkout.
    pub cwd: PathBuf,
    /// The tab's workspace lives on another machine.
    pub remote: bool,
    /// The workspace's home folder (TRU-212): a target may be it, or a
    /// worktree of it when it is a repo.
    pub home: PathBuf,
    /// The local repos the workspace lists (home included or not): a
    /// target must be one of them, one of their worktrees, or `home`.
    pub repos: Vec<PathBuf>,
}

impl CallerTab {
    fn parent(&self) -> DelegationParent {
        DelegationParent {
            session_uid: self.session_uid.clone(),
            chat_session_id: self.chat_session_id.clone(),
            workspace: self.workspace.clone(),
            cwd: self.cwd.clone(),
        }
    }

    fn refuse_remote(&self, tool: &str) -> Result<(), String> {
        if self.remote {
            return Err(format!(
                "{tool} runs Codex in the calling tab's checkout, and the tab's workspace \
                 {:?} is remote; remote delegations are not supported yet",
                self.workspace
            ));
        }
        Ok(())
    }
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `model` trimmed, `None` when blank, or an error naming the bad value.
fn codex_model(
    requested: Option<&str>,
    configured: Option<&str>,
) -> Result<Option<String>, String> {
    match clean(requested).or_else(|| clean(configured)) {
        None => Ok(None),
        Some(model) if is_model_name(&model) => Ok(Some(model)),
        Some(model) => Err(format!("model {model:?} is not a Codex model name")),
    }
}

fn user_model_choice(requested: bool, model: Option<&str>) -> Result<bool, String> {
    if requested && clean(model).is_none() {
        return Err("user_model_choice requires the model explicitly chosen by the user".into());
    }
    Ok(requested)
}

/// The review delegation `review_request` (or the Review… popover's Codex
/// path) asks for. `configured_model` is `review.codex_model`.
pub fn review_delegation(
    request: &ReviewDelegationRequest,
    caller: &CallerTab,
    configured_model: Option<&str>,
    previous: Option<String>,
) -> Result<NewDelegation, String> {
    caller.refuse_remote("review_request")?;
    if let Some(reviewer) = clean(request.reviewer.as_deref()) {
        if !reviewer.eq_ignore_ascii_case("codex") {
            return Err(format!(
                "reviewer {reviewer:?} is not supported: review_request runs Codex only. For a \
                 Claude review, spawn a review subagent with your own Agent tool"
            ));
        }
    }
    let base_ref = clean(request.base_ref.as_deref());
    let commit = clean(request.commit.as_deref());
    let mode = match request.target {
        ReviewTargetKind::Uncommitted => {
            if base_ref.is_some() || commit.is_some() {
                return Err("target \"uncommitted\" takes neither base_ref nor commit".to_string());
            }
            ReviewTargetMode::Uncommitted
        }
        ReviewTargetKind::Base => {
            if commit.is_some() {
                return Err("target \"base\" takes base_ref, not commit".to_string());
            }
            let Some(reference) = base_ref else {
                return Err(
                    "target \"base\" needs base_ref (the branch to diff against)".to_string(),
                );
            };
            if !is_safe_ref(&reference) {
                return Err(format!(
                    "base_ref {reference:?} is not a valid git reference"
                ));
            }
            ReviewTargetMode::Base { reference }
        }
        ReviewTargetKind::Commit => {
            if base_ref.is_some() {
                return Err("target \"commit\" takes commit, not base_ref".to_string());
            }
            let Some(sha) = commit else {
                return Err("target \"commit\" needs commit (a SHA)".to_string());
            };
            if !is_commit_sha(&sha) {
                return Err(format!(
                    "commit {sha:?} is not a commit SHA (7 to 40 hex characters)"
                ));
            }
            ReviewTargetMode::Commit { sha }
        }
    };
    let focus = clean(request.focus.as_deref());
    if focus
        .as_deref()
        .is_some_and(|focus| focus.chars().count() > MAX_FOCUS_CHARS)
    {
        return Err(format!("focus is longer than {MAX_FOCUS_CHARS} characters"));
    }
    let model = codex_model(request.model.as_deref(), configured_model)?;
    let mut options = requested_options(
        request.checkout.as_deref(),
        &[],
        request.effort,
        request.time_limit_minutes,
    )?;
    options.user_model_choice =
        user_model_choice(request.user_model_choice, request.model.as_deref())?;
    let target = ReviewTarget { mode, focus };
    Ok(NewDelegation {
        kind: DelegationKind::Review,
        parent: caller.parent(),
        child: DelegationChild::CodexReview {
            thread_id: None,
            model,
        },
        brief: format!("Codex review of {}", describe_target(&target)),
        target: Some(target),
        previous,
        options,
    })
}

/// The consult delegation `consult_request` (or the Consult… popover's Codex
/// path) asks for.
pub fn consult_delegation(
    request: &ConsultDelegationRequest,
    caller: &CallerTab,
    configured_model: Option<&str>,
    previous: Option<String>,
) -> Result<NewDelegation, String> {
    caller.refuse_remote("consult_request")?;
    let brief = request.brief.trim();
    if brief.is_empty() {
        return Err("consult_request needs a brief".to_string());
    }
    if brief.chars().count() > MAX_BRIEF_CHARS {
        return Err(format!(
            "the brief is longer than {MAX_BRIEF_CHARS} characters; summarise it"
        ));
    }
    let mut options = requested_options(
        request.checkout.as_deref(),
        &[],
        request.effort,
        request.time_limit_minutes,
    )?;
    options.user_model_choice =
        user_model_choice(request.user_model_choice, request.model.as_deref())?;
    Ok(NewDelegation {
        kind: DelegationKind::Consult,
        parent: caller.parent(),
        child: DelegationChild::CodexConsult {
            thread_id: None,
            model: codex_model(request.model.as_deref(), configured_model)?,
        },
        brief: brief.to_string(),
        target: None,
        previous,
        options,
    })
}

/// The Codex review the Review… popover asks for, in `review_request`'s
/// terms, so both paths validate alike. The page's "branch vs base" maps to
/// Codex `--base`, which also covers uncommitted changes.
pub fn review_request_from_popover(
    request: &crate::review_request::ReviewRequest,
) -> ReviewDelegationRequest {
    use crate::review_request::ReviewTarget as PageTarget;
    let (target, base_ref, commit) = match &request.target {
        PageTarget::Branch { base } => (ReviewTargetKind::Base, Some(base.clone()), None),
        PageTarget::Uncommitted => (ReviewTargetKind::Uncommitted, None, None),
        PageTarget::Commit { sha } => (ReviewTargetKind::Commit, None, Some(sha.clone())),
    };
    ReviewDelegationRequest {
        target,
        base_ref,
        commit,
        focus: request.focus.clone(),
        reviewer: Some("codex".to_string()),
        model: Some(request.model.clone()),
        user_model_choice: !request.model.trim().is_empty(),
        checkout: None,
        effort: None,
        time_limit_minutes: None,
    }
}

/// The request a Re-run of `delegation` makes: same kind, target, brief,
/// model and run options, following it as `previous`. The stored checkout
/// is checked against the workspace again before the run starts.
pub fn rerun_delegation(delegation: &Delegation) -> Result<NewDelegation, String> {
    let child = match &delegation.child {
        DelegationChild::CodexReview { model, .. } => DelegationChild::CodexReview {
            thread_id: None,
            model: model.clone(),
        },
        DelegationChild::CodexConsult { model, .. } => DelegationChild::CodexConsult {
            thread_id: None,
            model: model.clone(),
        },
        other => {
            return Err(format!(
                "delegation {} is not a Codex run ({other:?}) and cannot be re-run here",
                delegation.delegation_id
            ))
        }
    };
    Ok(NewDelegation {
        kind: delegation.kind,
        parent: delegation.parent.clone(),
        child,
        brief: delegation.brief.clone(),
        target: delegation.target.clone(),
        previous: Some(delegation.delegation_id.clone()),
        options: delegation.options.clone(),
    })
}

/// The implementation delegation `delegate_task` asks for: a worker in task
/// `task_id`, which the app has just created in the calling tab's
/// repository (or the requested repo), or set up around the requested
/// checkout. `options` are the request's, already checked
/// ([`resolve_targets`]). The worker's session is attached when its launch
/// starts.
pub fn worker_delegation(
    caller: &CallerTab,
    task_id: &str,
    title: &str,
    objective: &str,
    choice: &WorkerChoice,
    options: &DelegationRunOptions,
) -> Result<NewDelegation, String> {
    caller.refuse_remote("delegate_task")?;
    let title = title.trim();
    let objective = objective.trim();
    if title.is_empty() || objective.is_empty() {
        return Err("delegate_task needs a title and an objective".to_string());
    }
    if objective.chars().count() > MAX_BRIEF_CHARS {
        return Err(format!(
            "the objective is longer than {MAX_BRIEF_CHARS} characters; summarise it"
        ));
    }
    Ok(NewDelegation {
        kind: DelegationKind::Implement,
        parent: caller.parent(),
        child: DelegationChild::TaskSession {
            task_id: task_id.to_string(),
            task_session_id: None,
            conversation: None,
            preset_name: Some(choice.preset_name.clone()),
            model: choice.model.clone(),
            role: Some(choice.role),
        },
        brief: format!("{title}\n\n{objective}"),
        target: None,
        previous: None,
        options: options.clone(),
    })
}

/// The section a delegated worker's brief ends with: who is waiting, and
/// how to report through `task_update_handoff`.
pub fn report_back_section(delegation_id: &str, task_id: &str) -> String {
    format!(
        "Report back:\n\
This task is GitTerm delegation {delegation_id}: a coordinator chat handed it to you and is \
waiting for your report. Report through GitTerm's task_update_handoff tool for task {task_id}, \
from this session:\n\
- As you make progress, call it with status \"progress\" and a short summary of where you are.\n\
- When the objective is met (stop where \"Stop when\" says), call it once with status \"done\".\n\
- If you cannot go on without a human decision, access or missing context, call it with status \
\"blocked\" and say why in blockers.\n\
- Every report carries summary, decisions, next_steps and blockers. Keep them concise; do not \
paste transcripts or diffs.\n\
- Do not merge or push unless the objective says so."
    )
}

/// Which open worker delegation a `task_update_handoff` from task
/// `task_id` reports to. `hosted_session` is the task session the calling
/// tab hosts (S1 caller attribution), never an id the caller typed.
/// `Ok(None)`: no worker delegation is open on the task, so the handoff is
/// only a task handoff. An open one that the caller does not host is an
/// error, so nobody but the worker can complete or block it.
pub fn worker_report_target(
    open: &[&Delegation],
    task_id: &str,
    hosted_session: Option<&str>,
) -> Result<Option<String>, String> {
    if open.is_empty() {
        return Ok(None);
    }
    let hosted = |delegation: &&&Delegation| match &delegation.child {
        DelegationChild::TaskSession {
            task_session_id: Some(session),
            ..
        } => Some(session.as_str()) == hosted_session,
        _ => false,
    };
    match open.iter().find(hosted) {
        Some(delegation) => Ok(Some(delegation.delegation_id.clone())),
        None => Err(format!(
            "task {task_id} is delegation {}'s worker task, and only the worker's own GitTerm tab \
             can report done or blocked; this call did not come from it. Record notes with \
             status \"progress\" instead",
            open[0].delegation_id
        )),
    }
}

/// The worker's report as the delegation's result: a snapshot, so a later
/// task handoff cannot overwrite what the parent was told.
pub fn worker_result(handoff: TaskHandoff) -> DelegationResult {
    DelegationResult {
        handoff: Some(handoff),
        findings: None,
        reviewed: None,
    }
}

/// Stores a `task_update_handoff` (S6): the task handoff as before, and for
/// `done` / `blocked` from the worker's own session (`hosted_session`, the
/// task session the calling tab hosts) a snapshot into the open worker
/// delegation, which completes or blocks. Returns that delegation's id, or
/// `None` when the handoff only updated the task. The target is checked
/// before anything is written, so a refused report stores nothing.
pub fn record_handoff(
    store: &mut TaskStore,
    task_id: &str,
    handoff: TaskHandoff,
    status: HandoffStatus,
    hosted_session: Option<&str>,
    timestamp: &str,
) -> Result<Option<String>, String> {
    let report_to = if status == HandoffStatus::Progress {
        None
    } else {
        worker_report_target(
            &store.open_worker_delegations(task_id),
            task_id,
            hosted_session,
        )?
    };
    store
        .update_handoff_and_report(
            task_id,
            handoff,
            timestamp,
            report_to.as_deref().map(|id| (id, status)),
            None,
        )
        .map_err(|error| error.to_string())?;
    Ok(report_to)
}

/// Commit an authenticated agent worker's report on its own session,
/// along with the parent result when it has a delegation. Session ownership
/// is taken from the caller registry, never from the tool's session_id field.
pub fn record_agent_worker_report(
    store: &mut TaskStore,
    task_id: &str,
    handoff: TaskHandoff,
    status: crate::tasks::WorkerReportStatus,
    hosted_session: &str,
    timestamp: &str,
) -> Result<Option<String>, String> {
    let session = store
        .get(task_id)
        .and_then(|task| {
            task.sessions
                .iter()
                .find(|session| session.task_session_id == hosted_session)
        })
        .ok_or_else(|| format!("task {task_id} has no session {hosted_session}"))?;
    if session
        .worker
        .as_ref()
        .is_some_and(|worker| worker.report.is_some() || worker.exit.is_some())
    {
        return Err(format!(
            "task {task_id} session {hosted_session} is already finished"
        ));
    }
    let report_to = worker_report_target(
        &store.open_worker_delegations(task_id),
        task_id,
        Some(hosted_session),
    )?;
    store
        .update_handoff_and_report(
            task_id,
            handoff,
            timestamp,
            report_to
                .as_deref()
                .map(|id| (id, status.as_handoff_status())),
            Some((hosted_session, status)),
        )
        .map_err(|error| error.to_string())?;
    Ok(report_to)
}

/// Watchdogs may block only a currently active worker hosted by this
/// session. Repeated ticks and late probes cannot replace a worker report.
pub fn record_watchdog_handoff(
    store: &mut TaskStore,
    task_id: &str,
    session_id: &str,
    handoff: TaskHandoff,
    timestamp: &str,
) -> Result<Option<String>, String> {
    let active = store
        .open_worker_delegations(task_id)
        .iter()
        .any(|delegation| {
            delegation.status.is_active()
                && matches!(&delegation.child,
            DelegationChild::TaskSession { task_session_id: Some(id), .. } if id == session_id)
        });
    if !active {
        return Ok(None);
    }
    record_handoff(
        store,
        task_id,
        handoff,
        HandoffStatus::Blocked,
        Some(session_id),
        timestamp,
    )
}

/// The worker's tab as GitTerm sees it, for the card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerTab {
    /// No open tab hosts the worker's session.
    Closed,
    /// Open, with no live harness signal (restored, or the harness exited).
    Idle,
    Working,
    /// The harness waits for the human (Codex notify, Claude/pi title).
    AwaitingInput,
}

/// The card's worker state: queued, running, waiting, interrupted,
/// exited, or the delegation's own outcome (done, blocked, failed,
/// cancelled).
pub fn worker_session_state(
    status: &DelegationStatus,
    lifecycle: Option<TaskLifecycle>,
    tab: WorkerTab,
) -> &'static str {
    match status {
        DelegationStatus::Completed => return "done",
        DelegationStatus::Blocked => return "blocked",
        DelegationStatus::Failed { .. } => return "failed",
        DelegationStatus::Cancelled => return "cancelled",
        DelegationStatus::Requested | DelegationStatus::Running | DelegationStatus::Interrupted => {
        }
    }
    // An interrupted harness without a live tab has ended. The task lifecycle
    // can belong to a later delegation on the same task and must not revive it.
    if *status == DelegationStatus::Interrupted {
        match tab {
            WorkerTab::Idle => return "interrupted",
            WorkerTab::Closed => return "exited",
            WorkerTab::Working | WorkerTab::AwaitingInput => {}
        }
    }
    if lifecycle == Some(TaskLifecycle::Queued) {
        return "queued";
    }
    match tab {
        WorkerTab::AwaitingInput => "waiting",
        WorkerTab::Working => "running",
        WorkerTab::Closed => {
            if *status == DelegationStatus::Requested {
                "starting"
            } else {
                "exited"
            }
        }
        WorkerTab::Idle => match lifecycle {
            Some(TaskLifecycle::Interrupted) => "interrupted",
            Some(TaskLifecycle::Stopped | TaskLifecycle::Failed | TaskLifecycle::Completed) => {
                "exited"
            }
            _ => "running",
        },
    }
}

/// Resolve Open worker tab without creating or resuming a session.
pub fn worker_tab_target<T>(
    delegation: &Delegation,
    find: impl FnOnce(&str) -> Option<T>,
) -> Result<T, String> {
    match &delegation.child {
        DelegationChild::TaskSession {
            task_session_id: Some(session),
            ..
        } => find(session).ok_or_else(|| {
            "The worker's tab is closed. Open its task from the Tasks rail to resume it.".into()
        }),
        DelegationChild::TaskSession { .. } => {
            Err("The worker has not started yet (it is queued behind other tasks).".into())
        }
        _ => Err(format!(
            "delegation {} has no worker tab",
            delegation.delegation_id
        )),
    }
}

/// What the chat card and roster show about a worker beyond the record:
/// the task, where it works, its live state and latest progress line.
pub fn worker_card_info(
    delegation: &Delegation,
    task: Option<&TaskRecord>,
    tab: WorkerTab,
) -> Value {
    let (preset, model, role) = match &delegation.child {
        DelegationChild::TaskSession {
            preset_name,
            model,
            role,
            ..
        } => (
            preset_name.clone(),
            model.clone(),
            role.map(|role| role.label()),
        ),
        _ => (None, None, None),
    };
    let progress = task.and_then(|task| task.handoff.as_ref()).map(|handoff| {
        let line = handoff.summary.trim().lines().next().unwrap_or_default();
        (
            truncate_chars(line, PROGRESS_LINE_CHARS),
            handoff.updated_at.clone(),
        )
    });
    json!({
        "task_id": task.map(|task| task.task_id.clone()),
        "title": task.map(|task| task.title.clone()),
        "issue_key": task.and_then(|task| task.issue.as_ref()).map(|issue| issue.key.clone()),
        "preset": preset,
        "model": model,
        "role": role,
        "worktree_path": task.and_then(|task| task.worktree.path.clone()),
        "branch": task.map(|task| task.branch.clone()),
        "session_state": if delegation.superseded_by.is_some() { "superseded" } else { worker_session_state(
            &delegation.status,
            task.map(|task| task.lifecycle),
            tab,
        ) },
        "superseded_by": delegation.superseded_by,
        "tab_open": tab != WorkerTab::Closed,
        "progress": progress.as_ref().map(|(line, _)| line.clone()),
        "progress_at": progress.map(|(_, at)| at),
    })
}

#[cfg(feature = "agent-host")]
fn git_stdout(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_command()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| {
            format!(
                "could not run git {} in {}: {error}",
                args.join(" "),
                cwd.display()
            )
        })?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let stdout = String::from_utf8(output.stdout).map_err(|error| {
        format!(
            "git {} in {} printed invalid UTF-8: {error}",
            args.join(" "),
            cwd.display()
        )
    })?;
    // Git terminates this value with LF; all other characters belong to it.
    Ok(stdout.strip_suffix('\n').unwrap_or(&stdout).to_string())
}

/// Refuses a checkout Codex cannot review: not a directory, not a git work
/// tree, or without a commit. Blocking; call off the UI thread.
#[cfg(feature = "agent-host")]
pub fn check_checkout(cwd: &Path) -> Result<(), String> {
    check_checkout_as(cwd, "the calling tab's checkout")
}

/// [`check_checkout`], naming the checkout as `what` in its errors.
#[cfg(feature = "agent-host")]
fn check_checkout_as(cwd: &Path, what: &str) -> Result<(), String> {
    if !cwd.is_dir() {
        return Err(format!("{what} {} is not a directory", cwd.display()));
    }
    git_stdout(cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|error| format!("{what} {} is not a git checkout: {error}", cwd.display()))?;
    git_stdout(cwd, &["rev-parse", "--verify", "--quiet", "HEAD"]).map_err(|_| {
        format!(
            "the git checkout {} has no commits yet; Codex reviews need one",
            cwd.display()
        )
    })?;
    Ok(())
}

/// A request's run options before the paths are checked: `checkout` and
/// `add_dirs` as the agent gave them (checked by [`resolve_targets`] off
/// the UI thread), effort as is, the time limit bounded.
pub fn requested_options(
    checkout: Option<&Path>,
    add_dirs: &[PathBuf],
    effort: Option<ReasoningEffort>,
    time_limit_minutes: Option<u32>,
) -> Result<DelegationRunOptions, String> {
    if let Some(minutes) = time_limit_minutes {
        if minutes == 0 || minutes > MAX_TIME_LIMIT_MINUTES {
            return Err(format!(
                "time_limit_minutes {minutes} is out of range: give 1 to \
                 {MAX_TIME_LIMIT_MINUTES} minutes, or omit it for no limit"
            ));
        }
    }
    if add_dirs.len() > MAX_ADD_DIRS {
        return Err(format!(
            "add_dirs names {} folders; GitTerm takes at most {MAX_ADD_DIRS}",
            add_dirs.len()
        ));
    }
    Ok(DelegationRunOptions {
        checkout: checkout.map(Path::to_path_buf),
        add_dirs: add_dirs.to_vec(),
        effort,
        time_limit_minutes,
        user_model_choice: false,
    })
}

/// Where a `delegate_task` worker runs (TRU-212).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerPlace {
    /// A new task worktree from the calling tab's repository (the default).
    TabRepository,
    /// A new task worktree from this repository, as the agent gave it.
    Repository(PathBuf),
    /// This existing checkout, as the agent gave it; no new worktree.
    Checkout(PathBuf),
}

/// `delegate_task`'s target and run options before the paths are checked.
/// `checkout` and `repo` exclude each other; `checkout` is also stored in
/// the options, so the card can say where the worker runs.
pub fn worker_targets(
    request: &WorkerTargetRequest,
) -> Result<(WorkerPlace, DelegationRunOptions), String> {
    let place =
        match (&request.checkout, &request.repo) {
            (Some(_), Some(_)) => return Err(
                "delegate_task takes checkout (work in an existing checkout) or repo (make a new \
                 task worktree from that repository), not both"
                    .to_string(),
            ),
            (Some(checkout), None) => {
                if request
                    .base_reference
                    .as_deref()
                    .is_some_and(|base| !base.trim().is_empty())
                {
                    return Err(
                        "base_reference applies to a new task worktree; a worker in an existing \
                     checkout starts from what is checked out there"
                            .to_string(),
                    );
                }
                WorkerPlace::Checkout(checkout.clone())
            }
            (None, Some(repo)) => WorkerPlace::Repository(repo.clone()),
            (None, None) => WorkerPlace::TabRepository,
        };
    let checkout = match &place {
        WorkerPlace::Checkout(path) => Some(path.as_path()),
        _ => None,
    };
    let mut options = requested_options(
        checkout,
        &request.add_dirs,
        request.effort,
        request.time_limit_minutes,
    )?;
    options.user_model_choice =
        user_model_choice(request.user_model_choice, request.model.as_deref())?;
    Ok((place, options))
}

/// The canonical form of `path`, or an error naming `field` and the path.
#[cfg(feature = "agent-host")]
fn canonical(field: &str, path: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve {field} {}: {error}", path.display()))
}

/// The git top level of the folder an agent named as `field`: it must be
/// an absolute path to an existing directory inside a git work tree.
/// Canonical. Blocking.
#[cfg(feature = "agent-host")]
fn git_top_level(field: &str, path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err(format!("{field} is empty; give an absolute path"));
    }
    if !path.is_absolute() {
        return Err(format!(
            "{field} {} is not an absolute path",
            path.display()
        ));
    }
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(format!("{field} {} is not a directory", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("{field} {} does not exist", path.display()))
        }
        Err(error) => return Err(format!("cannot read {field} {}: {error}", path.display())),
    }
    let top = git_stdout(path, &["rev-parse", "--show-toplevel"]).map_err(|error| {
        format!(
            "{field} {} is not in a git work tree: {}",
            path.display(),
            or_unknown(&error)
        )
    })?;
    if top.is_empty() {
        return Err(format!(
            "{field} {} is not in a git work tree: git printed no top level",
            path.display()
        ));
    }
    canonical(field, Path::new(&top))
}

#[cfg(feature = "agent-host")]
fn or_unknown(text: &str) -> &str {
    if text.trim().is_empty() {
        "git gave no reason"
    } else {
        text
    }
}

/// The workspace's home and repos, canonical. A listed folder that is gone
/// is left out: nothing can run there.
#[cfg(feature = "agent-host")]
fn known_roots(caller: &CallerTab) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for dir in std::iter::once(&caller.home).chain(&caller.repos) {
        if let Ok(dir) = std::fs::canonicalize(dir) {
            if !roots.contains(&dir) {
                roots.push(dir);
            }
        }
    }
    roots
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(feature = "agent-host")]
struct ListedWorktree {
    path: PathBuf,
    is_main: bool,
}

#[cfg(feature = "agent-host")]
fn parse_listed_worktrees(stdout: &[u8]) -> Result<Vec<ListedWorktree>, String> {
    let text = std::str::from_utf8(stdout)
        .map_err(|error| format!("worktree list contains invalid UTF-8: {error}"))?;
    let records = text
        .strip_suffix("\0\0")
        .ok_or_else(|| "worktree list is missing its NUL record terminator".to_string())?;
    let mut worktrees = Vec::new();
    for (index, record) in records.split("\0\0").enumerate() {
        let mut attributes = record.split('\0');
        let path = attributes
            .next()
            .and_then(|field| field.strip_prefix("worktree "))
            .filter(|path| !path.is_empty() && Path::new(path).is_absolute())
            .ok_or_else(|| "worktree list record has no absolute worktree path".to_string())?;
        let mut excluded = false;
        for attribute in attributes {
            if attribute.is_empty() || attribute.starts_with("worktree ") {
                return Err("worktree list record contains an unexpected path field".to_string());
            }
            if attribute == "bare" || attribute == "prunable" || attribute.starts_with("prunable ")
            {
                excluded = true;
            }
        }
        if !excluded {
            worktrees.push(ListedWorktree {
                path: PathBuf::from(path),
                // Git lists the main worktree first, even when it is bare.
                is_main: index == 0,
            });
        }
    }
    Ok(worktrees)
}

/// Worktree records are hints, not proof of a live checkout's identity.
/// Keep only existing directories not marked bare/prunable; the matching
/// checkout's Git metadata is checked by `worktree_matches_repo` below.
#[cfg(feature = "agent-host")]
fn listed_repo_worktrees(repo: &Path) -> Result<Vec<ListedWorktree>, String> {
    let output = git_command()
        .args(["-C"])
        .arg(repo)
        .args([
            "--no-optional-locks",
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ])
        .output()
        .map_err(|error| format!("failed to list worktrees for {}: {error}", repo.display()))?;
    if !output.status.success() {
        return Err(format!(
            "git worktree list for {} failed: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let listed = parse_listed_worktrees(&output.stdout).map_err(|error| {
        format!(
            "cannot read git worktree list for {}: {error}",
            repo.display()
        )
    })?;
    let mut worktrees = Vec::new();
    for mut worktree in listed {
        if let Ok(path) = std::fs::canonicalize(&worktree.path) {
            if path.is_dir() {
                worktree.path = path;
                worktrees.push(worktree);
            }
        }
    }
    Ok(worktrees)
}

#[cfg(feature = "agent-host")]
fn canonical_git_dir(cwd: &Path, flag: &str) -> Result<PathBuf, String> {
    let printed = git_stdout(cwd, &["rev-parse", flag])?;
    if printed.is_empty() {
        return Err(format!(
            "git {flag} in {} printed no directory",
            cwd.display()
        ));
    }
    canonical(flag, &cwd.join(printed))
}

/// Capture repository identity without imposing worker main-checkout trust.
/// Blocking; call off the UI thread after the existing checkout authorization.
#[cfg(feature = "agent-host")]
pub fn repository_identity(cwd: &Path) -> Result<crate::tasks::RepositoryIdentity, String> {
    let common_dir = canonical_git_dir(cwd, "--git-common-dir").map_err(|error| {
        format!(
            "resolve delegation common directory {}: {error}",
            cwd.display()
        )
    })?;
    let source = git2::Repository::discover(cwd)
        .map_err(|error| format!("open delegation authority {}: {error}", cwd.display()))?;
    let remote_url = match source
        .config()
        .and_then(|config| config.get_string("remote.origin.url"))
    {
        Ok(url) => Some(url.trim().to_string()),
        Err(error) if error.code() == git2::ErrorCode::NotFound => None,
        Err(error) => {
            return Err(format!(
                "read delegation authority origin {}: {error}",
                cwd.display()
            ))
        }
    };
    Ok(crate::tasks::RepositoryIdentity {
        common_dir,
        remote_url,
    })
}

#[cfg(feature = "agent-host")]
fn worktree_matches_repo(worktree: &ListedWorktree, repo: &Path) -> Result<bool, String> {
    let path = &worktree.path;
    if git_top_level("worktree", path)? != *path {
        return Ok(false);
    }
    let common = canonical_git_dir(repo, "--git-common-dir")?;
    if canonical_git_dir(path, "--git-common-dir")? != common {
        return Ok(false);
    }
    let admin = canonical_git_dir(path, "--absolute-git-dir")?;
    if worktree.is_main {
        return Ok(admin == common);
    }
    let worktrees = common.join("worktrees");
    let metadata = std::fs::symlink_metadata(&worktrees)
        .map_err(|error| format!("cannot read {}: {error}", worktrees.display()))?;
    // Canonical comparisons must not let the admin container escape the repository.
    if metadata.file_type().is_symlink() {
        return Ok(false);
    }
    let worktrees = canonical("worktree admin container", &worktrees)?;
    if admin.parent() != Some(worktrees.as_path()) {
        return Ok(false);
    }
    let backlink_file = admin.join("gitdir");
    let backlink = std::fs::read_to_string(&backlink_file)
        .map_err(|error| format!("cannot read {}: {error}", backlink_file.display()))?;
    let backlink = backlink.strip_suffix('\n').unwrap_or(&backlink);
    if backlink.is_empty() {
        return Err(format!(
            "{} has an empty worktree backlink",
            backlink_file.display()
        ));
    }
    let backlink = canonical("worktree backlink", &admin.join(backlink))?;
    let entry = path.join(".git");
    let metadata = std::fs::symlink_metadata(&entry)
        .map_err(|error| format!("cannot read {}: {error}", entry.display()))?;
    // Reject borrowed metadata before resolving its case-preserving real path.
    if metadata.file_type().is_symlink() {
        return Ok(false);
    }
    Ok(backlink == canonical("worktree Git entry", &entry)?)
}

/// Whether the git top level `top` is the workspace's home, one of its
/// repos, or a worktree reported for one of them by git. Blocking.
#[cfg(feature = "agent-host")]
fn workspace_knows(top: &Path, roots: &[PathBuf]) -> Result<bool, Vec<String>> {
    if roots.iter().any(|root| root == top) {
        return Ok(true);
    }
    let mut errors = Vec::new();
    for root in roots {
        // Only a root that is a checkout itself has worktrees of its own: a
        // home folder inside some larger repository (a notes repo holding
        // the work folders) does not bring that repository in.
        if crate::workers::checkout_root(root).as_deref() != Some(root.as_path()) {
            continue;
        }
        match listed_repo_worktrees(root) {
            Ok(worktrees) => {
                for worktree in worktrees.iter().filter(|worktree| worktree.path == top) {
                    match worktree_matches_repo(worktree, root) {
                        Ok(true) => return Ok(true),
                        Ok(false) => {}
                        Err(error) => errors.push(error),
                    }
                }
            }
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(false)
    } else {
        Err(errors)
    }
}

#[cfg(feature = "agent-host")]
fn unknown_target(field: &str, given: &Path, top: &Path, caller: &CallerTab) -> String {
    let repos = if caller.repos.is_empty() {
        "none".to_string()
    } else {
        caller
            .repos
            .iter()
            .map(|repo| repo.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let top_note = if given == top {
        String::new()
    } else {
        format!(" (git top level {})", top.display())
    };
    format!(
        "{field} {}{top_note} is outside workspace {:?}: it is not its home ({}), one of its \
         repos ({repos}), or a worktree of them. Add the repository to the workspace first, or \
         name one of its checkouts",
        given.display(),
        caller.workspace,
        caller.home.display()
    )
}

/// Checks a checkout an agent named as `field` (TRU-212): absolute,
/// existing, in a git work tree, and known to the requesting chat's
/// workspace. Returns the work tree's top level, canonical. Blocking.
#[cfg(feature = "agent-host")]
pub fn resolve_checkout(field: &str, path: &Path, caller: &CallerTab) -> Result<PathBuf, String> {
    let top = git_top_level(field, path)?;
    let dir = canonical(field, path)?;
    if !dir.starts_with(&top) {
        return Err(unknown_target(field, path, &top, caller));
    }
    match workspace_knows(&top, &known_roots(caller)) {
        Ok(true) => Ok(top),
        Ok(false) => Err(unknown_target(field, path, &top, caller)),
        Err(errors) => Err(format!(
            "{}; git could not list some of the workspace's worktrees: {}",
            unknown_target(field, path, &top, caller),
            errors.join("; ")
        )),
    }
}

/// Checks a folder an agent named in `add_dirs`: like a checkout, except
/// that the workspace home and folders inside it count even when the home
/// is not a git repository (a piece of work's folder usually is not). The
/// folder itself is returned, canonical, not its top level. Blocking.
#[cfg(feature = "agent-host")]
pub fn resolve_add_dir(path: &Path, caller: &CallerTab) -> Result<PathBuf, String> {
    const FIELD: &str = "add_dirs entry";
    if !path.is_absolute() {
        return Err(format!(
            "{FIELD} {} is not an absolute path",
            path.display()
        ));
    }
    let dir = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => canonical(FIELD, path)?,
        Ok(_) => return Err(format!("{FIELD} {} is not a directory", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("{FIELD} {} does not exist", path.display()))
        }
        Err(error) => return Err(format!("cannot read {FIELD} {}: {error}", path.display())),
    };
    if let Ok(home) = std::fs::canonicalize(&caller.home) {
        if dir.starts_with(&home) {
            return Ok(dir);
        }
    }
    let top = resolve_checkout(FIELD, &dir, caller)?;
    // core.worktree can report an authorized top level for an outside repo.
    if !dir.starts_with(&top) {
        return Err(unknown_target(FIELD, &dir, &top, caller));
    }
    Ok(dir)
}

/// Checks a request's paths against the requesting chat's workspace and
/// replaces them with what was checked: the checkout's top level and each
/// extra folder canonical. Refuses, never falls back to the tab's
/// checkout. Blocking; call off the UI thread.
#[cfg(feature = "agent-host")]
pub fn resolve_targets(
    options: &mut DelegationRunOptions,
    caller: &CallerTab,
) -> Result<(), String> {
    if caller.remote && (options.checkout.is_some() || !options.add_dirs.is_empty()) {
        return Err(format!(
            "checkout and add_dirs name folders on this Mac, and workspace {:?} is remote; \
             remote delegations are not supported yet",
            caller.workspace
        ));
    }
    if let Some(checkout) = &options.checkout {
        options.checkout = Some(resolve_checkout("checkout", checkout, caller)?);
    }
    let mut dirs = Vec::with_capacity(options.add_dirs.len());
    for dir in &options.add_dirs {
        let dir = resolve_add_dir(dir, caller)?;
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    options.add_dirs = dirs;
    Ok(())
}

/// Checks a Codex run's paths ([`resolve_targets`]), then that the checkout
/// it runs in can be reviewed ([`check_checkout`]). Blocking.
#[cfg(feature = "agent-host")]
pub fn check_run(new: &mut NewDelegation, caller: &CallerTab) -> Result<(), String> {
    resolve_targets(&mut new.options, caller)?;
    match &new.options.checkout {
        Some(checkout) => check_checkout_as(checkout, "checkout"),
        None => check_checkout(&new.parent.cwd),
    }
}

/// A checkout's short name for the card and roster: its folder name.
pub fn checkout_name(path: &Path) -> String {
    crate::checkout_name::repo_name(path)
}

/// Why a Codex delegation run ended without a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunFailure {
    Failed(String),
    /// GitTerm stopped it at its `time_limit_minutes` (TRU-212).
    TimeLimit,
}

/// What the card shows as the reason a job stopped at its limit.
pub fn time_limit_message(minutes: u32, place: Option<&Path>, worker: bool) -> String {
    let limit = crate::codex_runner::describe_limit(std::time::Duration::from_secs(
        u64::from(minutes) * 60,
    ));
    let what = if worker {
        "GitTerm closed the worker's tab"
    } else {
        "GitTerm ended the Codex run"
    };
    match place {
        Some(place) => format!(
            "Stopped at the time limit ({limit}): {what}; it did not crash. Work so far is in {}.",
            place.display()
        ),
        None => format!("Stopped at the time limit ({limit}): {what}; it did not crash."),
    }
}

/// The checkout's HEAD commit, for the "branch has moved" banner. Blocking.
#[cfg(feature = "agent-host")]
pub fn current_head(cwd: &Path) -> Result<String, String> {
    git_stdout(cwd, &["rev-parse", "HEAD"])
        .map_err(|error| format!("could not read HEAD in {}: {error}", cwd.display()))
}

pub fn log_path(config_root: &Path, delegation_id: &str) -> PathBuf {
    config_root
        .join(DELEGATIONS_DIR)
        .join(format!("{delegation_id}.jsonl"))
}

/// The Codex run that carries `delegation` out.
pub fn codex_run(delegation: &Delegation, config_root: &Path) -> Result<CodexRun, String> {
    let id = &delegation.delegation_id;
    let Some((_, model)) = delegation.codex_child() else {
        return Err(format!("delegation {id} is not a Codex run"));
    };
    let kind = match delegation.kind {
        DelegationKind::Review => CodexRunKind::Review(
            delegation
                .target
                .clone()
                .ok_or_else(|| format!("review delegation {id} has no target"))?,
        ),
        DelegationKind::Consult => CodexRunKind::Consult {
            brief: delegation.brief.clone(),
        },
        DelegationKind::Implement => {
            return Err(format!(
                "delegation {id} is an implementation, not a Codex run"
            ))
        }
    };
    Ok(CodexRun {
        kind,
        cwd: delegation.run_checkout().to_path_buf(),
        model: model.map(str::to_string),
        // The caller adds them: whether they apply depends on the
        // workspace (TRU-174).
        guidelines: None,
        effort: delegation.options.effort,
        time_limit: delegation
            .options
            .time_limit_minutes
            .map(|minutes| std::time::Duration::from_secs(u64::from(minutes) * 60)),
        log_path: log_path(config_root, id),
    })
}

/// Queued Codex runs to start now, oldest first: `requested` delegations
/// with a Codex child that are not running, up to the free slots under
/// `max_concurrent` (zero counts as 1). `delegations` is in store order
/// (oldest first).
pub fn runs_to_start(
    delegations: &[Delegation],
    running: &HashSet<String>,
    max_concurrent: usize,
    policy: &crate::plan_limits::PolicyEvaluation,
    running_workers: usize,
) -> Vec<String> {
    runs_to_start_with_holds(
        delegations,
        running,
        max_concurrent,
        policy,
        running_workers,
        |_| {},
    )
}

pub(crate) fn runs_to_start_with_holds(
    delegations: &[Delegation],
    running: &HashSet<String>,
    max_concurrent: usize,
    policy: &crate::plan_limits::PolicyEvaluation,
    running_workers: usize,
    mut held: impl FnMut(&str),
) -> Vec<String> {
    let free = max_concurrent.max(1).saturating_sub(running.len());
    let mut selected = Vec::new();
    for delegation in delegations.iter().filter(|delegation| {
        delegation.status == DelegationStatus::Requested
            && delegation.codex_child().is_some()
            && !running.contains(&delegation.delegation_id)
    }) {
        if selected.len() >= free {
            break;
        }
        if policy.allows_start(
            crate::plan_limits::Provider::Codex,
            running_workers > 0 || !running.is_empty() || !selected.is_empty(),
            delegation.options.user_model_choice,
        ) {
            selected.push(delegation.delegation_id.clone());
        } else {
            held(&delegation.delegation_id);
        }
    }
    selected
}

/// The full record `delegation_get` returns: the stored delegation plus
/// where its log is.
pub fn delegation_record(delegation: &Delegation, config_root: &Path) -> Result<Value, String> {
    let mut value = serde_json::to_value(delegation).map_err(|error| {
        format!(
            "could not encode delegation {}: {error}",
            delegation.delegation_id
        )
    })?;
    if let Some(record) = value.as_object_mut() {
        for key in delegation.extra.keys() {
            record.remove(key);
        }
    }
    if delegation.codex_child().is_some() {
        value["log_path"] = Value::String(
            log_path(config_root, &delegation.delegation_id)
                .display()
                .to_string(),
        );
    }
    Ok(value)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// One row of `delegation_list`: enough to pick a delegation, not the result.
pub fn delegation_summary(delegation: &Delegation) -> Value {
    let mut row = json!({
        "delegation_id": delegation.delegation_id,
        "kind": delegation.kind.label(),
        "status": delegation.status.label(),
        "brief": truncate_chars(&delegation.brief, LIST_SUMMARY_CHARS),
        "created_at": delegation.created_at,
        "updated_at": delegation.updated_at,
    });
    if let DelegationStatus::Failed { message } = &delegation.status {
        row["error"] = Value::String(truncate_chars(message, LIST_SUMMARY_CHARS));
    }
    if let DelegationChild::TaskSession { task_id, .. } = &delegation.child {
        row["task_id"] = Value::String(task_id.clone());
    }
    if let Some(checkout) = &delegation.options.checkout {
        row["checkout"] = Value::String(checkout.display().to_string());
    }
    if delegation.time_limit_reached_at.is_some() {
        row["outcome"] = Value::String("stopped at the time limit".to_string());
    }
    if delegation.worker_recovery_required {
        row["worker_recovery_required"] = json!(true);
    }
    row["delivered"] = json!(delegation.is_delivered());
    if let Some(delivered_at) = &delegation.delivered_at {
        row["delivered_at"] = Value::String(delivered_at.clone());
    }
    if let Some(result) = &delegation.result {
        if let Some(findings) = &result.findings {
            row["verdict"] = Value::String(verdict_label(findings.verdict).to_string());
            row["finding_count"] = json!(findings.findings.len());
            row["summary"] = Value::String(truncate_chars(&findings.summary, LIST_SUMMARY_CHARS));
        } else if let Some(handoff) = &result.handoff {
            row["summary"] = Value::String(truncate_chars(&handoff.summary, LIST_SUMMARY_CHARS));
        }
    }
    row
}

/// `delegation_list`'s `status` filter, checked.
pub fn parse_status_filter(status: Option<&str>) -> Result<Option<&'static str>, String> {
    let Some(status) = clean(status) else {
        return Ok(None);
    };
    STATUS_FILTERS
        .iter()
        .find(|known| known.eq_ignore_ascii_case(&status))
        .map(|known| Some(*known))
        .ok_or_else(|| {
            format!(
                "status {status:?} is not one of {}",
                STATUS_FILTERS.join(", ")
            )
        })
}

/// `delegation_list`'s reply. `delegations` are the caller's, newest first
/// (`TaskStore::delegations_for_parent`).
pub fn delegation_list(delegations: &[&Delegation], status: Option<&str>) -> Result<Value, String> {
    let status = parse_status_filter(status)?;
    let rows: Vec<Value> = delegations
        .iter()
        .filter(|delegation| status.is_none_or(|status| delegation.status.label() == status))
        .map(|delegation| delegation_summary(delegation))
        .collect();
    Ok(json!({ "delegations": rows }))
}

pub fn verdict_label(verdict: ReviewVerdict) -> &'static str {
    match verdict {
        ReviewVerdict::Correct => "correct",
        ReviewVerdict::NeedsChanges => "needs_changes",
        ReviewVerdict::Unknown => "unknown",
    }
}

fn severity_label(severity: ReviewSeverity) -> &'static str {
    match severity {
        ReviewSeverity::P0 => "P0",
        ReviewSeverity::P1 => "P1",
        ReviewSeverity::P2 => "P2",
        ReviewSeverity::P3 => "P3",
    }
}

fn short_head(head: &str) -> &str {
    head.get(..7).unwrap_or(head)
}

/// Appends `block` (and a newline) when the whole message, with `footer`,
/// still fits `MAX_SEND_BYTES`.
fn push_if_fits(message: &mut String, block: &str, footer: &str) -> bool {
    if message.len() + block.len() + 1 + footer.len() > MAX_DELIVERY_CONTENT_BYTES {
        return false;
    }
    message.push_str(block);
    message.push('\n');
    true
}

/// Cuts `text` at a char boundary to at most `max_bytes` bytes.
fn cut_to_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The one message "Send to Claude" submits for a completed delegation: a
/// header with the verdict and counts, the selected findings (`selected`
/// finding ids, in reviewer order) or the consult's answer, and a pointer to
/// `delegation_get`. Never longer than `MAX_SEND_BYTES`; what does not fit
/// is named and left to `delegation_get`.
pub fn compose_send_message(
    delegation: &Delegation,
    selected: &[String],
) -> Result<String, String> {
    let id = &delegation.delegation_id;
    if DELIVERY_SOURCE_LINE.len() + 1 + DELIVERY_FOOTER_PREFIX.len() + id.len() > MAX_SEND_BYTES {
        return Err(format!("delegation {id} id is too long to send"));
    }
    if !delegation.is_sendable() {
        return Err(format!(
            "delegation {id} is {}; only a final outcome can be sent",
            delegation.status.label()
        ));
    }
    if let DelegationStatus::Failed { message } = &delegation.status {
        let outcome = if delegation.time_limit_reached_at.is_some() {
            "stopped at the time limit"
        } else {
            "failed"
        };
        let header = format!("{} delegation {id} {outcome}:\n", delegation.kind.label());
        let footer = format!("\nFull record: delegation_get {id}");
        let message = format!(
            "{header}{}{footer}",
            cut_to_bytes(
                message,
                MAX_DELIVERY_CONTENT_BYTES - header.len() - footer.len(),
            )
        );
        return Ok(with_delivery_source(message, id));
    }
    let Some(result) = &delegation.result else {
        return Err(format!("delegation {id} has no result"));
    };
    let footer = format!("Full record: delegation_get {id}");
    // A run in another checkout says where, so Claude reads its paths there
    // (TRU-212).
    let place = delegation
        .options
        .checkout
        .as_ref()
        .map(|checkout| format!(" in {}", checkout.display()))
        .unwrap_or_default();
    let reviewed = result
        .reviewed
        .as_ref()
        .map(|reviewed| {
            format!(
                "{place} at {}{}",
                short_head(&reviewed.head),
                if reviewed.dirty { ", dirty" } else { "" }
            )
        })
        .unwrap_or(place);
    let mut message = String::new();
    match delegation.kind {
        DelegationKind::Review => {
            let Some(findings) = &result.findings else {
                return Err(format!("review delegation {id} has no findings"));
            };
            let known: HashSet<&str> = findings.findings.iter().map(|f| f.id.as_str()).collect();
            if let Some(unknown) = selected.iter().find(|fid| !known.contains(fid.as_str())) {
                return Err(format!("delegation {id} has no finding {unknown}"));
            }
            let chosen: Vec<_> = findings
                .findings
                .iter()
                .filter(|finding| selected.contains(&finding.id))
                .collect();
            if chosen.is_empty() && !findings.findings.is_empty() {
                return Err("select at least one finding to send".to_string());
            }
            let mut counts: Vec<(ReviewSeverity, usize)> = Vec::new();
            for finding in &chosen {
                match counts
                    .iter_mut()
                    .find(|(severity, _)| *severity == finding.severity)
                {
                    Some((_, count)) => *count += 1,
                    None => counts.push((finding.severity, 1)),
                }
            }
            counts.sort();
            let counts = counts
                .iter()
                .map(|(severity, count)| format!("{count} {}", severity_label(*severity)))
                .collect::<Vec<_>>()
                .join(", ");
            let target = delegation
                .target
                .as_ref()
                .map(|target| format!(" of {}", describe_target(target)))
                .unwrap_or_default();
            let header = if findings.findings.is_empty() {
                format!(
                    "Codex review {id}{target}{reviewed}: verdict {}, no findings.",
                    verdict_label(findings.verdict)
                )
            } else {
                format!(
                    "Codex review {id}{target}{reviewed}: verdict {}, {} selected of {} findings ({counts}).",
                    verdict_label(findings.verdict),
                    chosen.len(),
                    findings.findings.len()
                )
            };
            push_if_fits(
                &mut message,
                cut_to_bytes(&header, MAX_SEND_BYTES / 2),
                &footer,
            );
            if !findings.structured || findings.findings.is_empty() {
                let summary = truncate_chars(&findings.summary, 2_000);
                if !summary.is_empty() {
                    push_if_fits(&mut message, &summary, &footer);
                }
            }
            let omission = |count: usize| {
                format!(
                    "… {count} more selected findings omitted; read them with delegation_get {id}.\n"
                )
            };
            let mut omitted = 0;
            for finding in &chosen {
                let location = match (&finding.file, finding.line_start) {
                    (Some(file), Some(line)) => format!(" {}:{line}", file.display()),
                    (Some(file), None) => format!(" {}", file.display()),
                    _ => String::new(),
                };
                let line = format!(
                    "{} [{}]{location} {}",
                    finding.id,
                    severity_label(finding.severity),
                    finding.title.trim()
                );
                let body = truncate_chars(&finding.body, FINDING_BODY_CHARS);
                let block = if body.is_empty() {
                    line.clone()
                } else {
                    format!("{line}\n    {}", body.replace('\n', "\n    "))
                };
                // Leave room for the longest omission note.
                let room_footer = format!("{}{footer}", omission(chosen.len()));
                if !push_if_fits(&mut message, &block, &room_footer)
                    && !push_if_fits(&mut message, cut_to_bytes(&line, 300), &room_footer)
                {
                    omitted += 1;
                }
            }
            if omitted > 0 {
                message.push_str(&omission(omitted));
            }
        }
        DelegationKind::Consult | DelegationKind::Implement => {
            let Some(handoff) = &result.handoff else {
                return Err(format!(
                    "{} delegation {id} has no handoff",
                    delegation.kind.label()
                ));
            };
            let header = if delegation.kind == DelegationKind::Consult {
                format!("Codex consult {id}{reviewed}:")
            } else {
                worker_send_header(delegation)
            };
            push_if_fits(
                &mut message,
                cut_to_bytes(&header, MAX_SEND_BYTES / 4),
                &footer,
            );
            let mut sections = vec![handoff.summary.trim().to_string()];
            for (heading, items) in [
                ("Decisions", &handoff.decisions),
                ("Next steps", &handoff.next_steps),
                ("Blockers", &handoff.blockers),
            ] {
                if !items.is_empty() {
                    let list = items
                        .iter()
                        .map(|item| format!("- {}", item.trim()))
                        .collect::<Vec<_>>()
                        .join("\n");
                    sections.push(format!("{heading}:\n{list}"));
                }
            }
            let note = "… (cut; the full answer is in delegation_get)\n";
            let budget = MAX_DELIVERY_CONTENT_BYTES - message.len() - footer.len() - note.len() - 2;
            let body = sections.join("\n\n");
            let cut = cut_to_bytes(&body, budget);
            message.push_str(cut);
            message.push('\n');
            if cut.len() < body.len() {
                message.push_str(note);
            }
        }
    }
    message.push_str(&footer);
    Ok(with_delivery_source(message, id))
}

/// Text GitTerm itself sends into a chat (delegation results, PR watch news,
/// plan-limit notices), led by the source line so the harness, the model and
/// the chat view can tell it from the user's own words.
pub fn from_gitterm(text: &str) -> String {
    format!("{DELIVERY_SOURCE_LINE}\n{text}")
}

pub use crate::chat::types::DeliveryCard;

fn with_delivery_source(message: String, id: &str) -> String {
    let footer = format!("{DELIVERY_FOOTER_PREFIX}{id}");
    let body = message
        .strip_suffix(&footer)
        .expect("composed delegation message ends with its full-record footer");
    let budget = MAX_DELIVERY_CONTENT_BYTES - footer.len();
    let body = cut_to_bytes(body, budget);
    let message = format!("{DELIVERY_SOURCE_LINE}\n{body}{footer}");
    debug_assert!(message.len() <= MAX_SEND_BYTES);
    message
}

/// The first line of a worker's "Send to Claude" message: who reported
/// what, on which task and branch.
fn worker_send_header(delegation: &Delegation) -> String {
    let id = &delegation.delegation_id;
    let outcome = match delegation.status {
        DelegationStatus::Interrupted => "was interrupted",
        DelegationStatus::Blocked => "is blocked",
        _ => "reports done",
    };
    let (task_id, who) = match &delegation.child {
        DelegationChild::TaskSession {
            task_id,
            preset_name,
            model,
            ..
        } => {
            let who = [preset_name.as_deref(), model.as_deref()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            (task_id.as_str(), who)
        }
        _ => ("?", String::new()),
    };
    let title = delegation.brief.lines().next().unwrap_or_default().trim();
    let who = if who.is_empty() {
        String::new()
    } else {
        format!(" ({who})")
    };
    format!("Worker {id}{who} {outcome}: {title}. Task {task_id}; task_get {task_id} has its worktree and branch.")
}

/// A "Send to Claude" message waiting for the parent's turn to end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSend {
    pub delegation_id: String,
    pub message: String,
    pub automatic: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendDecision {
    /// Submit now and persist delivery.
    SendNow,
    /// Claude is mid-turn: hold it and send when the turn ends.
    Hold,
    /// Sent before (survives replay and restart): do nothing.
    AlreadyDelivered,
    /// Already waiting for the turn to end: do nothing.
    AlreadyHeld,
}

/// What a press of "Send to Claude" does.
pub fn decide_send(
    streaming: bool,
    delivered: bool,
    held: &[HeldSend],
    delegation_id: &str,
) -> SendDecision {
    if delivered {
        SendDecision::AlreadyDelivered
    } else if held.iter().any(|send| send.delegation_id == delegation_id) {
        SendDecision::AlreadyHeld
    } else if streaming {
        SendDecision::Hold
    } else {
        SendDecision::SendNow
    }
}

/// Add final, undelivered outcomes to the same queue as manual sends.
/// Existing held selections are preserved. Progress never enters this queue.
pub fn queue_auto_sends(
    delegations: &[&Delegation],
    enabled: bool,
    held: &mut Vec<HeldSend>,
) -> Result<(), String> {
    held.retain(|send| enabled || !send.automatic);
    if !enabled {
        return Ok(());
    }
    for delegation in delegations {
        if !delegation.is_sendable()
            || delegation.is_delivered()
            || held
                .iter()
                .any(|send| send.delegation_id == delegation.delegation_id && !send.automatic)
        {
            continue;
        }
        let selected = delegation
            .result
            .as_ref()
            .and_then(|result| result.findings.as_ref())
            .map(|findings| {
                findings
                    .findings
                    .iter()
                    .map(|finding| finding.id.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let message = compose_send_message(delegation, &selected)?;
        if let Some(send) = held
            .iter_mut()
            .find(|send| send.delegation_id == delegation.delegation_id)
        {
            send.message = message;
        } else {
            held.push(HeldSend {
                delegation_id: delegation.delegation_id.clone(),
                message,
                automatic: true,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendBatch {
    pub delegation_ids: Vec<String>,
    pub message: String,
}

impl SendBatch {
    /// Failed submissions remain retryable without a durable in-flight marker.
    /// Accepted submissions retain their receipt in memory if saving fails;
    /// a crash before that receipt is saved can still cause a duplicate.
    pub fn record_submission(
        &self,
        store: &mut TaskStore,
        submitted: bool,
        timestamp: &str,
    ) -> Result<(), crate::tasks::TaskStoreError> {
        if submitted {
            store.mark_delegations_delivered(&self.delegation_ids, timestamp)?;
        }
        Ok(())
    }
}

/// Prefer the original chat tab; Resume as Chat can host the persisted
/// conversation under a new tab identity. Callers supply chat tabs with
/// their workspace's remote-identity flag; results stay on this machine.
pub fn parent_tab_id<'a>(
    parent: &DelegationParent,
    tabs: impl Iterator<Item = (usize, &'a str, Option<&'a str>, bool)> + Clone,
) -> Option<usize> {
    let tabs = tabs.filter(|(_, _, _, remote)| !remote);
    tabs.clone()
        .find(|(_, uid, _, _)| *uid == parent.session_uid)
        .or_else(|| {
            let chat = parent.chat_session_id.as_deref()?;
            tabs.into_iter().find(|(_, _, id, _)| *id == Some(chat))
        })
        .map(|(id, _, _, _)| id)
}

/// One bounded prompt for all waiting results. Reserve a full-record pointer
/// for each, sharing the remaining space equally. If even the pointers do not
/// fit, the overflow stays queued for the next turn.
pub fn next_held_send(held: &mut Vec<HeldSend>, streaming: bool) -> Option<SendBatch> {
    if streaming || held.is_empty() {
        return None;
    }
    if held.len() == 1 {
        let send = held.remove(0);
        return Some(SendBatch {
            delegation_ids: vec![send.delegation_id],
            message: send.message,
        });
    }
    let header = format!("{DELIVERY_SOURCE_LINE}\nDelegation results:\n");
    let mut count = 0;
    let mut reserved = header.len();
    for send in held.iter() {
        let minimum = format!("\n…\nFull record: delegation_get {}\n", send.delegation_id).len();
        if reserved + minimum > MAX_SEND_BYTES {
            break;
        }
        reserved += minimum;
        count += 1;
    }
    // A hand-edited store may contain an id too large even for a pointer.
    if count == 0 {
        return None;
    }
    let budget = (MAX_SEND_BYTES - reserved) / count;
    let mut message = header;
    let mut delegation_ids = Vec::new();
    for send in held.drain(..count) {
        let footer = format!("Full record: delegation_get {}", send.delegation_id);
        let body = send.message.strip_suffix(&footer).unwrap_or(&send.message);
        // The batch carries the source line once, at the top.
        let body = body
            .strip_prefix(DELIVERY_SOURCE_LINE)
            .and_then(|body| body.strip_prefix('\n'))
            .unwrap_or(body);
        message.push('\n');
        message.push_str(cut_to_bytes(body, budget));
        if body.len() > budget {
            message.push_str("…\n");
        } else if !message.ends_with('\n') {
            // The footer stays on its own line, where readers look for it.
            // The pointer reservation's unused "…" covers this byte.
            message.push('\n');
        }
        message.push_str(&footer);
        message.push('\n');
        delegation_ids.push(send.delegation_id);
    }
    debug_assert!(message.len() <= MAX_SEND_BYTES);
    Some(SendBatch {
        delegation_ids,
        message,
    })
}

/// The chat card payload (`__appendEvent({"kind":"delegation", ...})`):
/// the record, the latest Codex activity line, and whether a send is held.
pub fn card_payload(
    delegation: &Delegation,
    activity: Option<&str>,
    held: bool,
    worker: Option<Value>,
    config_root: &Path,
) -> Result<Value, String> {
    let mut payload = json!({
        "kind": "delegation",
        "delegation": delegation_record(delegation, config_root)?,
        "activity": activity,
        "held": held,
    });
    if let Some(worker) = worker {
        payload["worker"] = worker;
    }
    show_place(&mut payload, delegation);
    Ok(payload)
}

/// Where the job runs, in the card's own text (TRU-212): the page shows the
/// model in the card head and the roster row, so " · in <checkout>" goes
/// after it. A worker always names its worktree; a Codex run names its
/// checkout when it is not the calling tab's. A Codex review in another
/// checkout drops the reviewed HEAD from the card copy, since the page
/// compares it with the tab's own HEAD ("the branch has moved"), and
/// names it in the description instead. Only the card copy changes;
/// `delegation_get` keeps the record as stored.
fn show_place(payload: &mut Value, delegation: &Delegation) {
    let place = match &delegation.child {
        DelegationChild::TaskSession { .. } => payload["worker"]["worktree_path"]
            .as_str()
            .map(PathBuf::from)
            .or_else(|| delegation.options.checkout.clone()),
        _ => delegation
            .options
            .checkout
            .clone()
            .filter(|checkout| *checkout != delegation.parent.cwd),
    };
    let Some(place) = place else {
        return;
    };
    let name = checkout_name(&place);
    let with_place =
        |model: &Value| format!("{} · in {name}", model.as_str().unwrap_or("default model"));
    match &delegation.child {
        DelegationChild::TaskSession { .. } => {
            if let Some(worker) = payload.get_mut("worker").and_then(Value::as_object_mut) {
                let model = with_place(worker.get("model").unwrap_or(&Value::Null));
                worker.insert("model".to_string(), Value::String(model));
            }
        }
        _ => {
            if let Some(child) = payload
                .pointer_mut("/delegation/child")
                .and_then(Value::as_object_mut)
            {
                let model = with_place(child.get("model").unwrap_or(&Value::Null));
                child.insert("model".to_string(), Value::String(model));
            }
            if let Some(reviewed) = payload
                .pointer_mut("/delegation/result/reviewed")
                .and_then(Value::as_object_mut)
            {
                let head = reviewed
                    .remove("head")
                    .and_then(|head| head.as_str().map(|head| short_head(head).to_string()))
                    .unwrap_or_else(|| "?".to_string());
                let described = reviewed
                    .get("target_description")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let described = if described == "consult" || described.is_empty() {
                    format!("in {name} at {head}")
                } else {
                    format!("{described} · in {name} at {head}")
                };
                reviewed.insert("target_description".to_string(), Value::String(described));
            }
            // The page opens a finding's file against the tab's checkout,
            // so a repo-relative path becomes the target checkout's.
            if let Some(findings) = payload
                .pointer_mut("/delegation/result/findings/findings")
                .and_then(Value::as_array_mut)
            {
                for finding in findings {
                    let Some(file) = finding.get("file").and_then(Value::as_str) else {
                        continue;
                    };
                    if Path::new(file).is_relative() {
                        let absolute = place.join(file).display().to_string();
                        finding["file"] = Value::String(absolute);
                    }
                }
            }
        }
    }
}

#[cfg(all(test, feature = "agent-host"))]
mod tests {
    use super::*;
    use crate::delegation_test_support::test_task;
    use crate::tasks::{
        DelegationResult, ReviewFinding, ReviewFindings, ReviewedState, Reviewer, TaskHandoff,
    };

    fn caller() -> CallerTab {
        CallerTab {
            session_uid: "tab-uid".into(),
            chat_session_id: Some("claude-1".into()),
            workspace: "GitTerm".into(),
            cwd: PathBuf::from("/repo"),
            remote: false,
            home: PathBuf::from("/repo"),
            repos: Vec::new(),
        }
    }

    fn review_request(target: ReviewTargetKind) -> ReviewDelegationRequest {
        ReviewDelegationRequest {
            target,
            base_ref: None,
            commit: None,
            focus: None,
            reviewer: None,
            model: None,
            user_model_choice: false,
            checkout: None,
            effort: None,
            time_limit_minutes: None,
        }
    }

    #[test]
    fn review_requests_map_targets_and_refuse_bad_input() {
        let new = review_delegation(
            &review_request(ReviewTargetKind::Uncommitted),
            &caller(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(new.kind, DelegationKind::Review);
        assert_eq!(new.parent.session_uid, "tab-uid");
        assert_eq!(new.parent.cwd, PathBuf::from("/repo"));
        assert_eq!(new.target.unwrap().mode, ReviewTargetMode::Uncommitted);
        assert_eq!(
            new.child,
            DelegationChild::CodexReview {
                thread_id: None,
                model: None
            }
        );

        let mut base = review_request(ReviewTargetKind::Base);
        base.base_ref = Some(" v6 ".into());
        base.focus = Some("webview lifecycle".into());
        base.reviewer = Some("Codex".into());
        let new = review_delegation(&base, &caller(), Some("gpt-6-astra"), None).unwrap();
        let target = new.target.unwrap();
        assert_eq!(
            target.mode,
            ReviewTargetMode::Base {
                reference: "v6".into()
            }
        );
        assert_eq!(target.focus.as_deref(), Some("webview lifecycle"));
        assert!(new.brief.contains("against v6"), "{}", new.brief);
        // The configured Codex model applies when the request names none.
        assert_eq!(
            new.child,
            DelegationChild::CodexReview {
                thread_id: None,
                model: Some("gpt-6-astra".into())
            }
        );

        let mut commit = review_request(ReviewTargetKind::Commit);
        commit.commit = Some("4d018aa".into());
        commit.model = Some("gpt-6-sol".into());
        let new = review_delegation(&commit, &caller(), Some("ignored"), None).unwrap();
        assert_eq!(
            new.child,
            DelegationChild::CodexReview {
                thread_id: None,
                model: Some("gpt-6-sol".into())
            }
        );

        let errors = [
            review_request(ReviewTargetKind::Base),
            review_request(ReviewTargetKind::Commit),
            ReviewDelegationRequest {
                base_ref: Some("--upload-pack=x".into()),
                ..review_request(ReviewTargetKind::Base)
            },
            ReviewDelegationRequest {
                commit: Some("HEAD~1".into()),
                ..review_request(ReviewTargetKind::Commit)
            },
            ReviewDelegationRequest {
                commit: Some("abcdef1".into()),
                ..review_request(ReviewTargetKind::Uncommitted)
            },
            ReviewDelegationRequest {
                reviewer: Some("claude".into()),
                ..review_request(ReviewTargetKind::Uncommitted)
            },
            ReviewDelegationRequest {
                model: Some("x; rm -rf".into()),
                ..review_request(ReviewTargetKind::Uncommitted)
            },
        ];
        for request in errors {
            assert!(
                review_delegation(&request, &caller(), None, None).is_err(),
                "{request:?}"
            );
        }
        let remote = CallerTab {
            remote: true,
            ..caller()
        };
        let error = review_delegation(
            &review_request(ReviewTargetKind::Uncommitted),
            &remote,
            None,
            None,
        )
        .unwrap_err();
        assert!(error.contains("remote"), "{error}");
    }

    #[test]
    fn review_and_consult_record_bytes_keep_defaults_omissions_and_log_paths() {
        let review = delegation("review-fixture", DelegationStatus::Requested);
        let mut consult = Delegation::new_requested(
            consult_delegation(
                &ConsultDelegationRequest {
                    brief: "Keep artifacts.".into(),
                    ..Default::default()
                },
                &caller(),
                None,
                None,
            )
            .unwrap(),
            "2026-10-08T10:00:00Z",
        );
        consult.delegation_id = "consult-fixture".into();
        for (record, expected) in [
            (
                review,
                r#"{"brief":"Codex review of uncommitted changes","child":{"runner":"codex_review"},"created_at":"2026-10-08T10:00:00Z","delegation_id":"review-fixture","kind":"review","log_path":"/fixture/delegations/review-fixture.jsonl","parent":{"chat_session_id":"claude-1","cwd":"/repo","session_uid":"tab-uid","workspace":"GitTerm"},"status":{"state":"requested"},"target":{"mode":{"type":"uncommitted"}},"updated_at":"2026-10-08T10:00:00Z"}"#,
            ),
            (
                consult,
                r#"{"brief":"Keep artifacts.","child":{"runner":"codex_consult"},"created_at":"2026-10-08T10:00:00Z","delegation_id":"consult-fixture","kind":"consult","log_path":"/fixture/delegations/consult-fixture.jsonl","parent":{"chat_session_id":"claude-1","cwd":"/repo","session_uid":"tab-uid","workspace":"GitTerm"},"status":{"state":"requested"},"updated_at":"2026-10-08T10:00:00Z"}"#,
            ),
        ] {
            // PathBuf::join preserves the root spelling and appends native separators.
            let expected = if cfg!(windows) {
                expected.replace("/fixture/delegations/", r"/fixture\\delegations\\")
            } else {
                expected.to_string()
            };
            let encoded =
                serde_json::to_string(&delegation_record(&record, Path::new("/fixture")).unwrap())
                    .unwrap();
            assert_eq!(encoded, expected);
            let restored: Delegation = serde_json::from_str(&expected).unwrap();
            assert_eq!(restored, record);
        }
    }

    #[test]
    fn consult_requests_need_a_brief() {
        let new = consult_delegation(
            &ConsultDelegationRequest {
                brief: "  Should we split main.rs?  ".into(),
                model: None,
                ..Default::default()
            },
            &caller(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(new.kind, DelegationKind::Consult);
        assert_eq!(new.brief, "Should we split main.rs?");
        assert!(new.target.is_none());
        assert!(consult_delegation(
            &ConsultDelegationRequest {
                brief: "  ".into(),
                model: None,
                ..Default::default()
            },
            &caller(),
            None,
            None
        )
        .is_err());
        assert!(consult_delegation(
            &ConsultDelegationRequest {
                brief: "x".repeat(MAX_BRIEF_CHARS + 1),
                model: None,
                ..Default::default()
            },
            &caller(),
            None,
            None
        )
        .is_err());
    }

    fn delegation(id: &str, status: DelegationStatus) -> Delegation {
        let mut delegation = Delegation::new_requested(
            review_delegation(
                &review_request(ReviewTargetKind::Uncommitted),
                &caller(),
                None,
                None,
            )
            .unwrap(),
            "2026-10-08T10:00:00Z",
        );
        delegation.delegation_id = id.into();
        delegation.status = status;
        delegation
    }

    #[test]
    fn queued_reviews_recheck_the_hold_when_a_running_review_finishes() {
        use crate::plan_limits::{
            evaluate_policy, LimitWindow, PlanLimits, PlanLimitsFile, Provider, RoutingState,
        };
        let now = 1_800_000_000;
        let mut file = PlanLimitsFile::default();
        file.absorb(PlanLimits {
            provider: Provider::Codex,
            observed_at: now,
            local: Some(true),
            windows: vec![LimitWindow {
                label: "7d".into(),
                used_percent: Some(94.0),
                resets_at: Some(now + 86400),
            }],
            alerts: vec![],
            plan_type: None,
            credits: None,
        });
        let delegations = vec![delegation("queued", DelegationStatus::Requested)];
        assert!(runs_to_start(
            &delegations,
            &HashSet::from(["running".into()]),
            1,
            &evaluate_policy(&file, now),
            0
        )
        .is_empty());
        let evaluation = evaluate_policy(&file, now);
        file.policy = Some(evaluation.policy);
        file.codex.as_mut().unwrap().windows[0].used_percent = Some(95.0);
        assert_eq!(
            evaluate_policy(&file, now).report.routing.state,
            RoutingState::HoldCodex
        );
        // The running review finishes after the reading crosses the hold threshold.
        assert!(runs_to_start(
            &delegations,
            &HashSet::new(),
            1,
            &evaluate_policy(&file, now),
            0
        )
        .is_empty());
        file.policy = Some(evaluate_policy(&file, now).policy);
        assert!(runs_to_start(
            &delegations,
            &HashSet::new(),
            1,
            &evaluate_policy(&file, now + 3600),
            0
        )
        .is_empty());
        let reading = file.codex.as_mut().unwrap();
        reading.observed_at = now + crate::plan_limits::STATE_DWELL_SECS;
        reading.windows[0].resets_at = Some(now + crate::plan_limits::WEEK_SECS);
        reading.windows[0].used_percent = Some(1.0);
        let refreshed_at = reading.observed_at;
        assert_eq!(
            runs_to_start(
                &delegations,
                &HashSet::new(),
                1,
                &evaluate_policy(&file, refreshed_at),
                0
            ),
            vec!["queued".to_string()]
        );
    }

    #[test]
    fn popover_default_model_keeps_configured_selection_without_an_override() {
        let mut page = crate::review_request::ReviewRequest {
            target: crate::review_request::ReviewTarget::Uncommitted,
            focus: None,
            reviewer: crate::review_request::PopoverReviewer::Codex,
            model: String::new(),
        };
        let request = review_request_from_popover(&page);
        let new = review_delegation(&request, &caller(), Some("gpt-6-astra"), None).unwrap();
        assert!(!new.options.user_model_choice);
        page.model = "gpt-6-astra".into();
        assert!(review_request_from_popover(&page).user_model_choice);
    }

    #[test]
    fn only_explicit_user_model_choices_bypass_a_hold_and_survive_round_trip() {
        let mut request = review_request(ReviewTargetKind::Uncommitted);
        let configured = review_delegation(&request, &caller(), Some("gpt-6-astra"), None).unwrap();
        assert!(!configured.options.user_model_choice);
        request.model = Some("gpt-6-astra".into());
        let agent_choice = review_delegation(&request, &caller(), None, None).unwrap();
        assert!(!agent_choice.options.user_model_choice);
        request.user_model_choice = true;
        let explicit = review_delegation(&request, &caller(), None, None).unwrap();
        let explicit = Delegation::new_requested(explicit, "2026-11-05T12:00:00Z");
        let encoded = serde_json::to_vec(&explicit).unwrap();
        let decoded: Delegation = serde_json::from_slice(&encoded).unwrap();
        assert!(decoded.options.user_model_choice);
        assert!(
            rerun_delegation(&decoded)
                .unwrap()
                .options
                .user_model_choice
        );
        request.model = None;
        assert!(
            review_delegation(&request, &caller(), Some("gpt-6-astra"), None)
                .unwrap_err()
                .contains("requires the model")
        );
        let file = crate::plan_limits::PlanLimitsFile {
            codex: Some(crate::plan_limits::PlanLimits {
                provider: crate::plan_limits::Provider::Codex,
                observed_at: 1_800_000_000,
                local: Some(true),
                windows: vec![crate::plan_limits::LimitWindow {
                    label: "7d".into(),
                    used_percent: Some(95.0),
                    resets_at: Some(1_800_086_400),
                }],
                alerts: vec![],
                plan_type: None,
                credits: None,
            }),
            ..crate::plan_limits::PlanLimitsFile::default()
        };
        let policy = crate::plan_limits::evaluate_policy(&file, 1_800_000_000);
        let configured = Delegation::new_requested(configured, "2026-11-05T12:00:00Z");
        let agent_choice = Delegation::new_requested(agent_choice, "2026-11-05T12:00:00Z");
        let explicit_id = decoded.delegation_id.clone();
        assert_eq!(
            runs_to_start(
                &[configured, agent_choice, decoded],
                &HashSet::new(),
                1,
                &policy,
                0
            ),
            vec![explicit_id]
        );
    }

    #[test]
    fn busy_scheduler_counts_workers_and_reserves_capacity_for_the_same_batch() {
        use crate::plan_limits::{claude_limits, evaluate_policy, PlanLimitsFile, Provider};
        let mut file = PlanLimitsFile::default();
        let mut codex = claude_limits(
            &serde_json::json!({"unifiedWindows":{
                "seven_day":{"utilization":0.1,"resetsAt":1_800_086_400},
                "five_hour":{"utilization":0.8,"resetsAt":1_800_003_600}
            }}),
            1_800_000_000,
        );
        codex.provider = Provider::Codex;
        codex.local = Some(true);
        file.absorb(codex);
        let policy = evaluate_policy(&file, 1_800_000_000);
        let jobs = vec![
            delegation("one", DelegationStatus::Requested),
            delegation("two", DelegationStatus::Requested),
        ];
        assert_eq!(
            runs_to_start(&jobs, &HashSet::new(), 2, &policy, 0),
            vec!["one"]
        );
        assert!(runs_to_start(&jobs, &HashSet::new(), 2, &policy, 1).is_empty());
        assert!(runs_to_start(
            &jobs,
            &HashSet::from(["running-review".into()]),
            2,
            &policy,
            0
        )
        .is_empty());
    }

    #[test]
    fn queued_runs_start_oldest_first_up_to_the_cap() {
        let mut file = crate::plan_limits::PlanLimitsFile::default();
        let mut codex = crate::plan_limits::claude_limits(
            &serde_json::json!({"unifiedWindows":{"seven_day":{"utilization":0.1,"resetsAt":1_800_086_400}}}),
            1_800_000_000,
        );
        codex.provider = crate::plan_limits::Provider::Codex;
        codex.local = Some(true);
        file.absorb(codex);
        let policy = crate::plan_limits::evaluate_policy(&file, 1_800_000_000);
        let delegations = vec![
            delegation("a", DelegationStatus::Running),
            delegation("b", DelegationStatus::Requested),
            delegation("c", DelegationStatus::Completed),
            delegation("d", DelegationStatus::Requested),
            delegation("e", DelegationStatus::Requested),
        ];
        let running: HashSet<String> = ["a".to_string()].into();
        assert_eq!(
            runs_to_start(&delegations, &running, 2, &policy, 0),
            vec!["b".to_string()]
        );
        assert_eq!(
            runs_to_start(&delegations, &running, 3, &policy, 0),
            vec!["b".to_string(), "d".to_string()]
        );
        // Zero counts as one slot, which "a" holds.
        assert!(runs_to_start(&delegations, &running, 0, &policy, 0).is_empty());
        let none = HashSet::new();
        assert_eq!(
            runs_to_start(&delegations, &none, 0, &policy, 0),
            vec!["b".to_string()]
        );
        // A requested delegation already being started is not started twice.
        let starting: HashSet<String> = ["b".to_string()].into();
        assert_eq!(
            runs_to_start(&delegations, &starting, 2, &policy, 0),
            vec!["d".to_string()]
        );
    }

    #[test]
    fn list_filters_by_status_and_keeps_the_given_newest_first_order() {
        let newer = delegation("newer", DelegationStatus::Requested);
        let older = delegation(
            "older",
            DelegationStatus::Failed {
                message: "codex exited with code 1".into(),
            },
        );
        let list = delegation_list(&[&newer, &older], None).unwrap();
        let ids: Vec<&str> = list["delegations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["delegation_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["newer", "older"]);
        assert_eq!(list["delegations"][1]["error"], "codex exited with code 1");
        let failed = delegation_list(&[&newer, &older], Some("FAILED")).unwrap();
        assert_eq!(failed["delegations"].as_array().unwrap().len(), 1);
        assert!(delegation_list(&[&newer], Some("done")).is_err());
    }

    fn completed_review(findings: usize) -> Delegation {
        let mut delegation = delegation("d-7", DelegationStatus::Completed);
        delegation.result = Some(DelegationResult {
            handoff: None,
            findings: Some(ReviewFindings {
                verdict: ReviewVerdict::NeedsChanges,
                summary: "Two regressions".into(),
                findings: (1..=findings)
                    .map(|n| ReviewFinding {
                        id: format!("F{n}"),
                        severity: if n == 1 {
                            ReviewSeverity::P1
                        } else {
                            ReviewSeverity::P2
                        },
                        title: format!("Problem number {n}"),
                        body: "x".repeat(600),
                        file: Some(PathBuf::from("src/main.rs")),
                        line_start: Some(100 + n as u32),
                        line_end: Some(100 + n as u32),
                        confidence: Some(0.9),
                    })
                    .collect(),
                reviewer: Reviewer {
                    harness: "codex".into(),
                    model: None,
                    conversation_id: Some("t".into()),
                },
                structured: true,
            }),
            reviewed: Some(ReviewedState {
                head: "4d018aa0123456789".into(),
                dirty: true,
                target_description: "uncommitted changes".into(),
            }),
        });
        delegation
    }

    #[test]
    fn the_send_message_names_ids_counts_and_the_full_record_within_the_cap() {
        let review = completed_review(3);
        let message = compose_send_message(&review, &["F1".into(), "F3".into()]).unwrap();
        assert!(
            message.starts_with("GitTerm delivery (not typed by the user):\n"),
            "{message}"
        );
        assert!(message.contains("Codex review d-7 of uncommitted changes at 4d018aa, dirty: verdict needs_changes, 2 selected of 3 findings (1 P1, 1 P2)."), "{message}");
        assert!(
            message.contains("\nF1 [P1] src/main.rs:101 Problem number 1\n"),
            "{message}"
        );
        assert!(
            message.contains("\nF3 [P2] src/main.rs:103 Problem number 3\n"),
            "{message}"
        );
        assert!(!message.contains("F2 [P2]"));
        assert!(message.ends_with("Full record: delegation_get d-7"));
        assert!(is_delivery_message(&message));
        // Bodies are cut.
        assert!(!message.contains(&"x".repeat(FINDING_BODY_CHARS + 1)));

        // Many findings: capped at 8 KB, the omission named, the pointer kept.
        let big = completed_review(60);
        let all: Vec<String> = (1..=60).map(|n| format!("F{n}")).collect();
        let message = compose_send_message(&big, &all).unwrap();
        assert!(message.len() <= MAX_SEND_BYTES, "{}", message.len());
        assert!(
            message.contains("more selected findings omitted; read them with delegation_get d-7")
        );
        assert!(message.ends_with("Full record: delegation_get d-7"));
        assert!(message.contains("60 selected of 60 findings (1 P1, 59 P2)"));

        assert!(compose_send_message(&review, &[]).is_err());
        assert!(compose_send_message(&review, &["F9".into()]).is_err());
        assert!(compose_send_message(&delegation("r", DelegationStatus::Running), &[]).is_err());

        let clean = completed_review(0);
        let message = compose_send_message(&clean, &[]).unwrap();
        assert!(message.contains("no findings"), "{message}");
        assert!(message.contains("Two regressions"));
    }

    #[test]
    fn a_consult_message_carries_the_answer_and_is_cut_to_the_cap() {
        let mut consult = completed_review(0);
        consult.kind = DelegationKind::Consult;
        consult.result = Some(DelegationResult {
            handoff: Some(TaskHandoff {
                summary: "Split the module.".into(),
                decisions: vec!["Keep main.rs as the shell".into()],
                next_steps: vec!["Move the inbox".into()],
                blockers: Vec::new(),
                updated_by_session_id: None,
                updated_at: "t".into(),
            }),
            findings: None,
            reviewed: None,
        });
        let message = compose_send_message(&consult, &[]).unwrap();
        assert!(message.starts_with("GitTerm delivery (not typed by the user):\n"));
        assert!(message.ends_with("Full record: delegation_get d-7"));
        assert!(message.len() <= MAX_SEND_BYTES);
        assert_eq!(
            message,
            "GitTerm delivery (not typed by the user):\nCodex consult d-7:\nSplit the module.\n\nDecisions:\n- Keep main.rs as the shell\n\nNext steps:\n- Move the inbox\nFull record: delegation_get d-7"
        );
        if let Some(handoff) = consult.result.as_mut().and_then(|r| r.handoff.as_mut()) {
            handoff.summary = "é".repeat(10_000);
        }
        let message = compose_send_message(&consult, &[]).unwrap();
        assert!(message.len() <= MAX_SEND_BYTES);
        assert!(message.contains("(cut; the full answer is in delegation_get)"));
        assert!(message.ends_with("Full record: delegation_get d-7"));
    }

    #[test]
    fn failed_delivery_has_source_and_footer_and_delivery_predicate_is_precise() {
        let failed = delegation(
            "d-fail",
            DelegationStatus::Failed {
                message: "runner exited".into(),
            },
        );
        let message = compose_send_message(&failed, &[]).unwrap();
        assert!(message.starts_with("GitTerm delivery (not typed by the user):\n"));
        assert!(message.ends_with("Full record: delegation_get d-fail"));
        assert!(message.len() <= MAX_SEND_BYTES);
        assert!(is_delivery_message(&message));
        assert!(!is_delivery_message(
            "A user mentions delegation_get in the middle."
        ));
        assert!(!is_delivery_message(
            "I pasted this: GitTerm delivery (not typed by the user):"
        ));
    }

    #[test]
    fn gitterm_notices_without_a_delegation_are_delivery_cards() {
        let notice = from_gitterm("GitTerm PR watch: acme/api#12: checks failed.\nsecond line");
        assert!(notice.starts_with("GitTerm delivery (not typed by the user):\n"));
        assert_eq!(
            delivery_card(&notice),
            Some(DeliveryCard {
                header: "GitTerm PR watch: acme/api#12: checks failed.".into(),
                delegation_id: String::new(),
                body: "second line".into(),
            })
        );
        assert_eq!(delivery_card("run the tests"), None);
    }

    #[test]
    fn sends_hold_while_streaming_and_flush_together_at_turn_end() {
        let mut held = Vec::new();
        assert_eq!(decide_send(false, false, &held, "a"), SendDecision::SendNow);
        assert_eq!(decide_send(true, false, &held, "a"), SendDecision::Hold);
        held.push(HeldSend {
            delegation_id: "a".into(),
            message: format!("{DELIVERY_SOURCE_LINE}\nA\nFull record: delegation_get a"),
            automatic: false,
        });
        held.push(HeldSend {
            delegation_id: "b".into(),
            message: "B".into(),
            automatic: false,
        });
        assert_eq!(
            decide_send(true, false, &held, "a"),
            SendDecision::AlreadyHeld
        );
        assert_eq!(
            decide_send(false, true, &held, "c"),
            SendDecision::AlreadyDelivered
        );
        // A turn that is still going (a queued message restarted it) flushes nothing.
        assert_eq!(next_held_send(&mut held, true), None);
        let batch = next_held_send(&mut held, false).unwrap();
        assert_eq!(batch.delegation_ids, ["a", "b"]);
        assert!(batch.message.contains("A") && batch.message.contains("B"));
        // The batch names GitTerm once, at the top, and reads as one card.
        assert!(batch
            .message
            .starts_with(&format!("{DELIVERY_SOURCE_LINE}\nDelegation results:\n")));
        assert_eq!(batch.message.matches(DELIVERY_SOURCE_LINE).count(), 1);
        let card = delivery_card(&batch.message).unwrap();
        assert_eq!(card.header, "Delegation results:");
        assert_eq!(card.delegation_id, "");
        assert_eq!(next_held_send(&mut held, false), None);
    }

    #[test]
    fn failed_submission_and_crash_before_acknowledgement_leave_results_retryable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(crate::tasks::TASKS_FILE_NAME);
        let mut store = TaskStore::load(&path).unwrap();
        let finished = completed_review(1);
        let mut requested = finished.clone();
        requested.status = DelegationStatus::Requested;
        requested.result = None;
        store.insert_delegation(requested).unwrap();
        store
            .complete_delegation("d-7", finished.result.unwrap(), "t2")
            .unwrap();
        let mut held = Vec::new();
        queue_auto_sends(&[store.delegation("d-7").unwrap()], true, &mut held).unwrap();
        let batch = next_held_send(&mut held, false).unwrap();

        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
        drop(receiver);
        let submitted = sender.send(batch.message.clone()).is_ok();
        assert!(!submitted);
        batch
            .record_submission(&mut store, submitted, "t3")
            .unwrap();
        let result = store.delegation("d-7").unwrap();
        assert!(!result.is_delivered());
        assert_eq!(
            decide_send(false, result.is_delivered(), &held, "d-7"),
            SendDecision::SendNow
        );
        let card = card_payload(result, None, false, None, temp.path()).unwrap();
        assert!(card["delegation"].get("delivered").is_none());
        assert!(card["delegation"].get("delivered_at").is_none());

        // A later tick reconstructs the failed batch from the durable results.
        queue_auto_sends(&[result], true, &mut held).unwrap();
        assert_eq!(next_held_send(&mut held, false).unwrap(), batch);
        // Simulate a crash after preparing the send (no acknowledgement).
        drop(store);
        let store = TaskStore::load(&path).unwrap();
        held.clear();
        queue_auto_sends(&[store.delegation("d-7").unwrap()], true, &mut held).unwrap();
        let retry = next_held_send(&mut held, false).unwrap();
        assert_eq!(retry, batch);

        // Accept the retry, then crash before writing the acknowledgement:
        // a duplicate is allowed, but the result must remain resendable.
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(retry.message.clone()).unwrap();
        drop(store);
        let mut store = TaskStore::load(&path).unwrap();
        assert!(!store.delegation("d-7").unwrap().is_delivered());
        assert_eq!(receiver.try_recv().unwrap(), retry.message);
        retry.record_submission(&mut store, true, "t4").unwrap();
        let store = TaskStore::load(&path).unwrap();
        assert!(store.delegation("d-7").unwrap().is_delivered());
        queue_auto_sends(&[store.delegation("d-7").unwrap()], true, &mut held).unwrap();
        assert!(next_held_send(&mut held, false).is_none());
    }

    #[test]
    fn resumed_chat_receives_pending_results_by_persisted_conversation() {
        let mut result = completed_review(1);
        result.parent.chat_session_id = Some("conversation-1".into());
        let original = (
            1,
            result.parent.session_uid.as_str(),
            Some("conversation-1"),
            false,
        );
        let resumed = (2, "fresh-tab-uid", Some("conversation-1"), false);
        let unrelated = (3, "other-tab", Some("conversation-2"), false);
        assert_eq!(
            parent_tab_id(&result.parent, [resumed, original].into_iter()),
            Some(1)
        );
        let tabs = [unrelated, resumed];
        assert_eq!(parent_tab_id(&result.parent, tabs.into_iter()), Some(2));
        assert_eq!(parent_tab_id(&result.parent, [unrelated].into_iter()), None);
        let pending: Vec<_> = [&result]
            .into_iter()
            .filter(|d| parent_tab_id(&d.parent, tabs.into_iter()) == Some(2))
            .collect();
        let mut held = Vec::new();
        queue_auto_sends(&pending, true, &mut held).unwrap();
        assert_eq!(
            next_held_send(&mut held, false).unwrap().delegation_ids,
            ["d-7"]
        );
        result.parent.chat_session_id = None;
        assert_eq!(parent_tab_id(&result.parent, tabs.into_iter()), None);
    }

    #[test]
    fn parent_routing_excludes_other_machines_even_with_matching_identity() {
        let mut result = completed_review(1);
        result.parent.chat_session_id = Some("conversation-1".into());
        let remote = (20, "remote-tab", Some("conversation-1"), true);
        let local = (30, "local-resume", Some("conversation-1"), false);
        assert_eq!(parent_tab_id(&result.parent, [remote].into_iter()), None);
        assert_eq!(
            parent_tab_id(&result.parent, [remote, local].into_iter()),
            Some(30)
        );
        // A copied tab uid must not bypass the machine boundary either.
        let copied = (
            40,
            result.parent.session_uid.as_str(),
            Some("conversation-1"),
            true,
        );
        assert_eq!(parent_tab_id(&result.parent, [copied].into_iter()), None);
        assert_eq!(
            parent_tab_id(&result.parent, [copied, local].into_iter()),
            Some(30)
        );
    }

    #[test]
    fn accepted_submission_is_not_requeued_when_acknowledgement_write_fails() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(crate::tasks::TASKS_FILE_NAME);
        let mut store = TaskStore::load(&path).unwrap();
        let finished = completed_review(1);
        let mut requested = finished.clone();
        requested.status = DelegationStatus::Requested;
        requested.result = None;
        store.insert_delegation(requested).unwrap();
        store
            .complete_delegation("d-7", finished.result.unwrap(), "t2")
            .unwrap();
        let mut held = Vec::new();
        queue_auto_sends(&[store.delegation("d-7").unwrap()], true, &mut held).unwrap();
        let batch = next_held_send(&mut held, false).unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        sender.send(batch.message.clone()).unwrap();

        // Keep the durable result, but prevent atomic replacement on every OS.
        let saved = temp.path().join("saved.json");
        std::fs::rename(&path, &saved).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(batch.record_submission(&mut store, true, "t3").is_err());
        for _ in 0..3 {
            assert!(store.retry_delivery_acknowledgements().is_err());
            queue_auto_sends(&[store.delegation("d-7").unwrap()], true, &mut held).unwrap();
            assert!(
                next_held_send(&mut held, false).is_none(),
                "accepted prompt was queued again"
            );
            assert_eq!(
                decide_send(
                    false,
                    store.delegation("d-7").unwrap().is_delivered(),
                    &held,
                    "d-7"
                ),
                SendDecision::AlreadyDelivered
            );
        }
        assert_eq!(receiver.try_recv().unwrap(), batch.message);
        assert!(receiver.try_recv().is_err());
        // A restart still uses the durable marker; the crash window is retryable.
        assert!(!TaskStore::load(&saved)
            .unwrap()
            .delegation("d-7")
            .unwrap()
            .is_delivered());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&saved, &path).unwrap();
        store.retry_delivery_acknowledgements().unwrap();
        let reloaded = TaskStore::load(&path).unwrap();
        let result = reloaded.delegation("d-7").unwrap();
        assert!(result.is_delivered());
        assert_eq!(result.delivered_at.as_deref(), Some("t3"));
        queue_auto_sends(&[result], true, &mut held).unwrap();
        assert!(next_held_send(&mut held, false).is_none());
    }

    #[test]
    fn automatic_delivery_is_once_while_idle_and_survives_reload() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(crate::tasks::TASKS_FILE_NAME);
        let mut store = TaskStore::load(&path).unwrap();
        let finished = completed_review(3);
        let mut requested = finished.clone();
        requested.status = DelegationStatus::Requested;
        requested.result = None;
        store.insert_delegation(requested).unwrap();
        store
            .complete_delegation("d-7", finished.result.unwrap(), "t2")
            .unwrap();
        let mut held = Vec::new();
        queue_auto_sends(
            &store.delegations_for_parent(&caller().session_uid),
            true,
            &mut held,
        )
        .unwrap();
        let batch = next_held_send(&mut held, false).unwrap();
        assert_eq!(batch.delegation_ids, ["d-7"]);
        assert!(batch.message.contains("3 selected of 3 findings"));
        store
            .mark_delegations_delivered(&batch.delegation_ids, "t3")
            .unwrap();
        let store = TaskStore::load(&path).unwrap();
        assert!(store.delegation("d-7").unwrap().delivered);
        queue_auto_sends(
            &store.delegations_for_parent(&caller().session_uid),
            true,
            &mut held,
        )
        .unwrap();
        assert!(next_held_send(&mut held, false).is_none());

        // Old records omit the additive flag and timestamp and remain unsent.
        let mut old = serde_json::to_value(completed_review(0)).unwrap();
        old.as_object_mut().unwrap().remove("delivered");
        old.as_object_mut().unwrap().remove("delivered_at");
        let old: Delegation = serde_json::from_value(old).unwrap();
        assert!(!old.is_delivered());
        queue_auto_sends(&[&old], true, &mut held).unwrap();
        assert!(next_held_send(&mut held, false).is_some());
    }

    #[test]
    fn automatic_results_wait_batch_and_setting_off_restores_manual_delivery() {
        let review = completed_review(2);
        let mut failure = delegation(
            "failed",
            DelegationStatus::Failed {
                message: "runner exited".into(),
            },
        );
        let progress = delegation("running", DelegationStatus::Running);
        let mut held = Vec::new();
        queue_auto_sends(&[&review, &progress], true, &mut held).unwrap();
        assert!(next_held_send(&mut held, true).is_none());
        queue_auto_sends(&[&review, &failure], true, &mut held).unwrap();
        assert_eq!(held.len(), 2); // Repeated ticks do not duplicate results.
        assert!(next_held_send(&mut held, true).is_none());
        let batch = next_held_send(&mut held, false).unwrap();
        assert_eq!(batch.delegation_ids, ["d-7", "failed"]);
        assert!(batch.message.contains("runner exited"));
        assert!(batch.message.contains("2 selected of 2 findings"));
        assert!(next_held_send(&mut held, false).is_none());

        failure.time_limit_reached_at = Some("t2".into());
        assert!(compose_send_message(&failure, &[])
            .unwrap()
            .contains("stopped at the time limit"));
        queue_auto_sends(&[&review], true, &mut held).unwrap();
        queue_auto_sends(&[&review], false, &mut held).unwrap();
        assert!(held.is_empty());
        assert!(!review.is_delivered());
        // Manual selections still work with automatic delivery off.
        held.push(HeldSend {
            delegation_id: "d-7".into(),
            message: compose_send_message(&review, &["F1".into()]).unwrap(),
            automatic: false,
        });
        queue_auto_sends(&[&review], false, &mut held).unwrap();
        assert!(next_held_send(&mut held, false)
            .unwrap()
            .message
            .contains("1 selected of 2 findings"));
    }

    #[test]
    fn batches_keep_the_byte_bound_and_every_full_record_pointer() {
        let mut held = Vec::new();
        for id in ["first", "second", "third"] {
            held.push(HeldSend {
                delegation_id: id.into(),
                message: format!("{}\nFull record: delegation_get {id}", "é".repeat(4_000)),
                automatic: true,
            });
        }
        let batch = next_held_send(&mut held, false).unwrap();
        assert!(batch.message.len() <= MAX_SEND_BYTES);
        assert_eq!(batch.delegation_ids.len(), 3);
        for id in &batch.delegation_ids {
            assert!(batch
                .message
                .contains(&format!("Full record: delegation_get {id}")));
        }
        assert!(held.is_empty());
    }

    #[test]
    fn a_held_automatic_report_uses_the_latest_result() {
        let mut result = completed_review(1);
        let mut held = Vec::new();
        queue_auto_sends(&[&result], true, &mut held).unwrap();
        result
            .result
            .as_mut()
            .unwrap()
            .findings
            .as_mut()
            .unwrap()
            .findings[0]
            .title = "Updated finding".into();
        queue_auto_sends(&[&result], true, &mut held).unwrap();
        assert_eq!(held.len(), 1);
        assert!(next_held_send(&mut held, false)
            .unwrap()
            .message
            .contains("Updated finding"));
    }

    #[test]
    fn more_pointers_than_fit_wait_without_losing_or_duplicating_results() {
        let mut held: Vec<HeldSend> = (0..200)
            .map(|i| HeldSend {
                delegation_id: format!("00000000-0000-0000-0000-{i:012}"),
                message: "Result".into(),
                automatic: true,
            })
            .collect();
        let first = next_held_send(&mut held, false).unwrap();
        assert!(!held.is_empty());
        assert!(first.message.len() <= MAX_SEND_BYTES);
        assert!(next_held_send(&mut held, true).is_none());
        let second = next_held_send(&mut held, false).unwrap();
        assert!(second.message.len() <= MAX_SEND_BYTES);
        assert!(held.is_empty());
        let ids: HashSet<_> = first
            .delegation_ids
            .iter()
            .chain(&second.delegation_ids)
            .collect();
        assert_eq!(ids.len(), 200);
    }

    #[test]
    fn codex_runs_follow_the_delegation() {
        let review = delegation("r-1", DelegationStatus::Requested);
        let run = codex_run(&review, Path::new("/cfg")).unwrap();
        assert_eq!(run.cwd, PathBuf::from("/repo"));
        assert_eq!(run.log_path, PathBuf::from("/cfg/delegations/r-1.jsonl"));
        assert!(matches!(run.kind, CodexRunKind::Review(_)));
        let record = delegation_record(&review, Path::new("/cfg")).unwrap();
        assert_eq!(record["log_path"], "/cfg/delegations/r-1.jsonl");
        assert_eq!(record["status"]["state"], "requested");
        let rerun = rerun_delegation(&completed_review(1)).unwrap();
        assert_eq!(rerun.previous.as_deref(), Some("d-7"));
        assert_eq!(rerun.target, review.target);
    }

    fn worker_choice() -> WorkerChoice {
        crate::workers::resolve_worker(
            &[crate::workers::PresetRef {
                name: "Codex",
                command: "codex",
            }],
            None,
            None,
            None,
            &crate::workers::ModelPolicy::default(),
        )
        .unwrap()
    }

    fn handoff(summary: &str, blockers: &[&str]) -> TaskHandoff {
        TaskHandoff {
            summary: summary.to_string(),
            decisions: vec!["Kept the PNG path".to_string()],
            next_steps: vec!["Review the branch".to_string()],
            blockers: blockers.iter().map(|item| item.to_string()).collect(),
            updated_by_session_id: Some("session-1".to_string()),
            updated_at: "2026-10-08T10:05:00Z".to_string(),
        }
    }

    fn session(id: &str) -> crate::tasks::TaskSessionRecord {
        crate::tasks::TaskSessionRecord {
            task_session_id: id.to_string(),
            label: "Codex".to_string(),
            harness: None,
            conversation: None,
            objective_delivery: crate::tasks::ObjectiveDeliveryState::Delivered,
            worker: None,
            extra: Default::default(),
            launch_identity: None,
            created_at: "t".to_string(),
            updated_at: "t".to_string(),
        }
    }

    #[test]
    fn agent_worker_report_survives_store_reopen_and_rejects_a_replacement() {
        use crate::tasks::{WorkerReport, WorkerReportStatus};

        for status in [WorkerReportStatus::Done, WorkerReportStatus::Blocked] {
            for delegated in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("tasks.json");
                let mut store = TaskStore::load(&path).unwrap();
                let mut task = crate::delegation_test_support::test_task("task-1", root.path());
                task.lifecycle = crate::tasks::TaskLifecycle::Ready;
                task.sessions.push(session("session-1"));
                store.insert(task).unwrap();
                store
                    .record_lifecycle_signal(
                        "task-1",
                        crate::tasks::TaskLifecycle::Running,
                        None,
                        "t0",
                    )
                    .unwrap();
                let delegation_id = delegated.then(|| {
                    let delegation = Delegation::new_requested(
                        worker_delegation(
                            &caller(),
                            "task-1",
                            "Run the job",
                            "Exit with a report",
                            &worker_choice(),
                            &DelegationRunOptions::default(),
                        )
                        .unwrap(),
                        "t1",
                    );
                    let id = delegation.delegation_id.clone();
                    store.insert_delegation(delegation).unwrap();
                    store
                        .attach_worker_session(&id, "session-1", None, "t2")
                        .unwrap();
                    id
                });

                let mut raw: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                raw["future_document_field"] = serde_json::json!({"keep":[1, null, 2]});
                raw["tasks"][0]["future_task_field"] = serde_json::json!(true);
                raw["tasks"][0]["sessions"][0]["future_session_field"] = serde_json::json!("kept");
                if delegated {
                    raw["delegations"][0]["future_delegation_field"] = serde_json::json!(42);
                }
                std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();
                let mut store = TaskStore::load(&path).unwrap();

                let accepted = handoff("Committed before exit", &[]);
                assert_eq!(
                    record_agent_worker_report(
                        &mut store,
                        "task-1",
                        accepted.clone(),
                        status,
                        "session-1",
                        "t3",
                    )
                    .unwrap(),
                    delegation_id,
                );
                drop(store);
                let mut reopened = TaskStore::load(&path).unwrap();
                assert!(reopened
                    .worker_session_report("task-1", "session-1")
                    .is_some());
                let task = reopened.get("task-1").unwrap();
                assert_eq!(task.handoff.as_ref(), Some(&accepted));
                let value = crate::task_host::task_control_value(task, &[]).unwrap();
                assert!(value.get("future_task_field").is_none());
                assert!(value["sessions"][0].get("future_session_field").is_none());
                let worker = task.sessions[0].worker.as_ref().unwrap();
                assert_eq!(
                    worker.report.as_ref(),
                    Some(&WorkerReport {
                        status,
                        handoff: accepted.clone()
                    })
                );
                assert_eq!(worker.exit, None);
                if let Some(id) = delegation_id {
                    let delegation = reopened.delegation(&id).unwrap();
                    assert!(delegation_record(delegation, root.path())
                        .unwrap()
                        .get("future_delegation_field")
                        .is_none());
                    assert_eq!(
                        delegation.status,
                        match status {
                            WorkerReportStatus::Done => DelegationStatus::Completed,
                            WorkerReportStatus::Blocked => DelegationStatus::Blocked,
                        },
                    );
                    assert_eq!(
                        delegation.result.as_ref().unwrap().handoff.as_ref(),
                        Some(&accepted)
                    );
                }
                let before = std::fs::read(&path).unwrap();
                let saved: serde_json::Value = serde_json::from_slice(&before).unwrap();
                assert_eq!(saved["future_document_field"], raw["future_document_field"]);
                assert_eq!(
                    saved["tasks"][0]["future_task_field"],
                    raw["tasks"][0]["future_task_field"]
                );
                assert_eq!(
                    saved["tasks"][0]["sessions"][0]["future_session_field"],
                    raw["tasks"][0]["sessions"][0]["future_session_field"],
                );
                if delegated {
                    assert_eq!(
                        saved["delegations"][0]["future_delegation_field"],
                        raw["delegations"][0]["future_delegation_field"],
                    );
                }
                assert!(record_agent_worker_report(
                    &mut reopened,
                    "task-1",
                    handoff("Replacement", &[]),
                    WorkerReportStatus::Done,
                    "session-1",
                    "t4",
                )
                .is_err());
                assert_eq!(std::fs::read(&path).unwrap(), before);
            }
        }
    }

    #[test]
    fn agent_worker_guard_receipt_requires_exact_session_and_native_birth() {
        use crate::tasks::{
            LaunchIdentity, WorkerExitDisposition, WorkerExitReceipt, WorkerSessionFacts,
        };

        let mut worker = session("session-1");
        let leader = LaunchIdentity {
            pid: 1234,
            birth: "56789".into(),
        };
        worker.launch_identity = Some(leader.clone());
        let mut receipt = WorkerExitReceipt {
            session_id: "session-1".into(),
            leader,
            disposition: WorkerExitDisposition::Interrupted,
            code: None,
            groups: None,
            tracking_failed: false,
            tracking: None,
            checkout_busy: false,
        };
        assert!(!receipt.matches(&worker));
        worker.worker = Some(Box::new(WorkerSessionFacts {
            guarded: true,
            ..Default::default()
        }));
        assert!(receipt.matches(&worker));
        worker.worker.as_mut().unwrap().tracks_groups = true;
        assert!(!receipt.matches(&worker));
        receipt.tracking = Some(crate::tasks::WorkerProcessTracking {
            marker: uuid::Uuid::new_v4().to_string(),
            groups: Default::default(),
        });
        assert!(receipt.matches(&worker));
        receipt.session_id = "session-2".into();
        assert!(!receipt.matches(&worker));
        receipt.session_id = "session-1".into();
        receipt.leader.birth = "10000".into();
        assert!(!receipt.matches(&worker));
    }

    #[test]
    fn worker_delegations_carry_the_choice_and_refuse_remote_or_empty_requests() {
        let choice = worker_choice();
        let new = worker_delegation(
            &caller(),
            "task-1",
            " Fix export ",
            "Do it.",
            &choice,
            &DelegationRunOptions::default(),
        )
        .unwrap();
        assert_eq!(new.kind, DelegationKind::Implement);
        assert_eq!(new.brief, "Fix export\n\nDo it.");
        assert_eq!(new.parent.session_uid, "tab-uid");
        assert_eq!(
            new.child,
            DelegationChild::TaskSession {
                task_id: "task-1".into(),
                task_session_id: None,
                conversation: None,
                preset_name: Some("Codex".into()),
                model: Some("gpt-6-luna".into()),
                role: Some(crate::workers::WorkerRole::Scoped),
            }
        );
        let mut remote = caller();
        remote.remote = true;
        assert!(worker_delegation(
            &remote,
            "t",
            "a",
            "b",
            &choice,
            &DelegationRunOptions::default()
        )
        .unwrap_err()
        .contains("remote"));
        assert!(worker_delegation(
            &caller(),
            "t",
            "a",
            " ",
            &choice,
            &DelegationRunOptions::default()
        )
        .is_err());
    }

    #[test]
    fn the_report_back_section_names_the_delegation_and_the_statuses() {
        let section = report_back_section("d-42", "task-9");
        assert!(section.starts_with("Report back:\n"), "{section}");
        for needle in [
            "GitTerm delegation d-42",
            "task_update_handoff tool for task task-9",
            "status \"progress\"",
            "status \"done\"",
            "status \"blocked\"",
            "summary, decisions, next_steps and blockers",
            "Do not merge or push unless the objective says so.",
        ] {
            assert!(section.contains(needle), "{needle} missing from {section}");
        }
    }

    #[test]
    fn each_worker_final_report_can_be_sent_in_automatic_and_manual_modes() {
        for automatic in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join(crate::tasks::TASKS_FILE_NAME);
            let mut store = TaskStore::load(&path).unwrap();
            store.insert(test_task("task-1", temp.path())).unwrap();
            let worker = Delegation::new_requested(
                worker_delegation(
                    &caller(),
                    "task-1",
                    "Fix",
                    "Do it",
                    &worker_choice(),
                    &DelegationRunOptions::default(),
                )
                .unwrap(),
                "t1",
            );
            let id = worker.delegation_id.clone();
            store.insert_delegation(worker).unwrap();
            store
                .upsert_session("task-1", session("session-1"), "t2")
                .unwrap();
            store
                .attach_worker_session(&id, "session-1", None, "t2")
                .unwrap();
            for (status, summary, timestamp) in [
                (HandoffStatus::Blocked, "Need access", "t3"),
                (HandoffStatus::Blocked, "Need a different decision", "t5"),
                (HandoffStatus::Done, "Fixed, tests pass", "t7"),
            ] {
                record_handoff(
                    &mut store,
                    "task-1",
                    handoff(summary, &[]),
                    status,
                    Some("session-1"),
                    timestamp,
                )
                .unwrap();
                store = TaskStore::load(&path).unwrap();
                let result = store.delegation(&id).unwrap();
                assert!(!result.is_delivered());
                assert_eq!(result.delivered_at, None);
                let card = card_payload(result, None, false, None, temp.path()).unwrap();
                assert!(card["delegation"].get("delivered").is_none());
                assert!(card["delegation"].get("delivered_at").is_none());
                let mut held = Vec::new();
                queue_auto_sends(&[result], automatic, &mut held).unwrap();
                if !automatic {
                    assert!(held.is_empty());
                    assert_eq!(
                        decide_send(false, result.is_delivered(), &held, &id),
                        SendDecision::SendNow
                    );
                    held.push(HeldSend {
                        delegation_id: id.clone(),
                        message: compose_send_message(result, &[]).unwrap(),
                        automatic: false,
                    });
                }
                let batch = next_held_send(&mut held, false).unwrap();
                assert!(batch.message.contains(summary));
                batch
                    .record_submission(&mut store, true, timestamp)
                    .unwrap();
                store = TaskStore::load(&path).unwrap();
                assert!(store.delegation(&id).unwrap().is_delivered());
            }
        }
    }

    #[test]
    fn watchdog_reports_once_and_cannot_overwrite_a_worker_result() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(temp.path().join(crate::tasks::TASKS_FILE_NAME)).unwrap();
        store.insert(test_task("task-watch", temp.path())).unwrap();
        let delegation = Delegation::new_requested(
            worker_delegation(
                &caller(),
                "task-watch",
                "Fix",
                "Do it",
                &worker_choice(),
                &DelegationRunOptions::default(),
            )
            .unwrap(),
            "t1",
        );
        let id = delegation.delegation_id.clone();
        store.insert_delegation(delegation).unwrap();
        store
            .upsert_session("task-watch", session("worker"), "t2")
            .unwrap();
        store
            .attach_worker_session(&id, "worker", None, "t2")
            .unwrap();
        let report = handoff(
            "Worker stuck at startup\nScreen tail:\nTrust this folder?",
            &["No session"],
        );
        assert!(
            record_watchdog_handoff(&mut store, "task-watch", "other", report.clone(), "t3")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            record_watchdog_handoff(&mut store, "task-watch", "worker", report.clone(), "t3")
                .unwrap(),
            Some(id.clone())
        );
        assert_eq!(
            store.delegation(&id).unwrap().status,
            DelegationStatus::Blocked
        );
        assert!(record_watchdog_handoff(
            &mut store,
            "task-watch",
            "worker",
            handoff("duplicate", &[]),
            "t4"
        )
        .unwrap()
        .is_none());
        assert_eq!(
            store
                .get("task-watch")
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            report.summary
        );
        record_handoff(
            &mut store,
            "task-watch",
            handoff("Finished", &[]),
            HandoffStatus::Done,
            Some("worker"),
            "t5",
        )
        .unwrap();
        assert!(
            record_watchdog_handoff(&mut store, "task-watch", "worker", report, "t6")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .get("task-watch")
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            "Finished"
        );
    }

    #[test]
    fn only_the_workers_own_session_reports_done_or_blocked() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(temp.path().join(crate::tasks::TASKS_FILE_NAME)).unwrap();
        store.insert(test_task("task-1", temp.path())).unwrap();
        // No delegation: done is just a task handoff.
        let none = record_handoff(
            &mut store,
            "task-1",
            handoff("Plain task", &[]),
            HandoffStatus::Done,
            None,
            "t1",
        )
        .unwrap();
        assert_eq!(none, None);

        let delegation = Delegation::new_requested(
            worker_delegation(
                &caller(),
                "task-1",
                "Fix",
                "Do it.",
                &worker_choice(),
                &DelegationRunOptions::default(),
            )
            .unwrap(),
            "t2",
        );
        let id = delegation.delegation_id.clone();
        store.insert_delegation(delegation).unwrap();
        store
            .upsert_session("task-1", session("session-1"), "t3")
            .unwrap();
        store
            .attach_worker_session(&id, "session-1", None, "t3")
            .unwrap();

        // The coordinator (or another task tab) cannot complete it, and the
        // refused call stores nothing.
        let error = record_handoff(
            &mut store,
            "task-1",
            handoff("I say it is done", &[]),
            HandoffStatus::Done,
            Some("session-2"),
            "t4",
        )
        .unwrap_err();
        assert!(
            error.contains("only the worker's own GitTerm tab"),
            "{error}"
        );
        assert_eq!(
            store
                .get("task-1")
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            "Plain task"
        );
        // Progress from anyone only updates the task handoff.
        assert_eq!(
            record_handoff(
                &mut store,
                "task-1",
                handoff("Halfway", &[]),
                HandoffStatus::Progress,
                None,
                "t5",
            )
            .unwrap(),
            None
        );
        assert_eq!(
            store.delegation(&id).unwrap().status,
            DelegationStatus::Running
        );

        let blocked = record_handoff(
            &mut store,
            "task-1",
            handoff("Need a key", &["No staging access"]),
            HandoffStatus::Blocked,
            Some("session-1"),
            "t6",
        )
        .unwrap();
        assert_eq!(blocked.as_deref(), Some(id.as_str()));
        assert_eq!(
            store.delegation(&id).unwrap().status,
            DelegationStatus::Blocked
        );
        let done = record_handoff(
            &mut store,
            "task-1",
            handoff("Export fixed, tests pass", &[]),
            HandoffStatus::Done,
            Some("session-1"),
            "t7",
        )
        .unwrap();
        assert_eq!(done.as_deref(), Some(id.as_str()));
        let completed = store.delegation(&id).unwrap();
        assert_eq!(completed.status, DelegationStatus::Completed);
        assert_eq!(
            completed
                .result
                .as_ref()
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            "Export fixed, tests pass"
        );
        // A later task handoff does not change the snapshot the parent got.
        record_handoff(
            &mut store,
            "task-1",
            handoff("Tidying up", &[]),
            HandoffStatus::Progress,
            Some("session-1"),
            "t8",
        )
        .unwrap();
        assert_eq!(
            store
                .delegation(&id)
                .unwrap()
                .result
                .as_ref()
                .unwrap()
                .handoff
                .as_ref()
                .unwrap()
                .summary,
            "Export fixed, tests pass"
        );
    }

    #[test]
    fn the_worker_card_state_mirrors_the_task_session() {
        use DelegationStatus as S;
        use WorkerTab as T;
        let running = Some(TaskLifecycle::Running);
        assert_eq!(
            worker_session_state(&S::Requested, Some(TaskLifecycle::Queued), T::Closed),
            "queued"
        );
        assert_eq!(
            worker_session_state(&S::Requested, Some(TaskLifecycle::Ready), T::Closed),
            "starting"
        );
        assert_eq!(
            worker_session_state(&S::Running, running, T::Working),
            "running"
        );
        assert_eq!(
            worker_session_state(
                &S::Running,
                Some(TaskLifecycle::WaitingForInput),
                T::AwaitingInput
            ),
            "waiting"
        );
        assert_eq!(
            worker_session_state(&S::Running, Some(TaskLifecycle::Stopped), T::Idle),
            "exited"
        );
        assert_eq!(
            worker_session_state(&S::Running, running, T::Closed),
            "exited"
        );
        assert_eq!(
            worker_session_state(&S::Running, Some(TaskLifecycle::Interrupted), T::Idle),
            "interrupted"
        );
        assert_eq!(
            worker_session_state(&S::Running, running, T::Idle),
            "running"
        );
        for lifecycle in [
            TaskLifecycle::Draft,
            TaskLifecycle::Preparing,
            TaskLifecycle::Ready,
            TaskLifecycle::Queued,
            TaskLifecycle::Running,
            TaskLifecycle::WaitingForInput,
            TaskLifecycle::Completed,
            TaskLifecycle::Failed,
            TaskLifecycle::Stopped,
            TaskLifecycle::Interrupted,
            TaskLifecycle::Archived,
        ] {
            assert_eq!(
                worker_session_state(&S::Interrupted, Some(lifecycle), T::Idle),
                "interrupted",
                "lifecycle {lifecycle:?} must not revive an idle interrupted worker"
            );
            assert_eq!(
                worker_session_state(&S::Interrupted, Some(lifecycle), T::Closed),
                "exited",
                "lifecycle {lifecycle:?} must not revive a closed interrupted worker"
            );
        }
        assert_eq!(
            worker_session_state(&S::Interrupted, Some(TaskLifecycle::Running), T::Working),
            "running"
        );
        assert_eq!(
            worker_session_state(&S::Completed, running, T::AwaitingInput),
            "done"
        );
        assert_eq!(
            worker_session_state(&S::Blocked, running, T::Working),
            "blocked"
        );
        assert_eq!(
            worker_session_state(
                &S::Failed {
                    message: "x".into()
                },
                running,
                T::Closed
            ),
            "failed"
        );
    }

    #[test]
    fn worker_cards_and_sends_carry_the_task_and_the_handoff() {
        let temp = tempfile::tempdir().unwrap();
        let mut task = test_task("task-1", Path::new("/worktrees/tru-150"));
        task.handoff = Some(handoff("Wrote the failing test\nthen more", &[]));
        let mut worker = Delegation::new_requested(
            worker_delegation(
                &caller(),
                "task-1",
                "Fix export",
                "Do it.",
                &worker_choice(),
                &DelegationRunOptions::default(),
            )
            .unwrap(),
            "t1",
        );
        worker.delegation_id = "d-9".into();
        let info = worker_card_info(&worker, Some(&task), WorkerTab::Working);
        assert_eq!(info["preset"], "Codex");
        assert_eq!(info["model"], "gpt-6-luna");
        assert_eq!(info["role"], "scoped");
        assert_eq!(info["branch"], "tracey/tru-150-excalidraw-export");
        assert_eq!(info["worktree_path"], "/worktrees/tru-150");
        assert_eq!(info["issue_key"], "TRU-150");
        assert_eq!(info["session_state"], "running");
        assert_eq!(info["progress"], "Wrote the failing test");
        assert_eq!(info["tab_open"], true);
        let card = card_payload(&worker, None, false, Some(info), temp.path()).unwrap();
        assert_eq!(card["worker"]["title"], "Fix the Excalidraw export");
        assert!(card["delegation"].get("log_path").is_none());

        // Nothing to send while it runs; a blocked or done report sends.
        assert!(compose_send_message(&worker, &[]).is_err());
        worker.status = DelegationStatus::Blocked;
        worker.result = Some(worker_result(handoff("Need a key", &["No staging access"])));
        let blocked = compose_send_message(&worker, &[]).unwrap();
        assert!(
            blocked.starts_with(
                "GitTerm delivery (not typed by the user):\nWorker d-9 (Codex · gpt-6-luna) is blocked: Fix export. Task task-1;"
            ),
            "{blocked}"
        );
        assert!(
            blocked.contains("Blockers:\n- No staging access"),
            "{blocked}"
        );
        assert!(
            blocked.ends_with("Full record: delegation_get d-9"),
            "{blocked}"
        );
        assert!(blocked.len() <= MAX_SEND_BYTES);
        worker.status = DelegationStatus::Completed;
        worker.result = Some(worker_result(handoff(&"x".repeat(20_000), &[])));
        let done = compose_send_message(&worker, &[]).unwrap();
        assert!(done.contains("reports done"), "{done}");
        assert!(done.len() <= MAX_SEND_BYTES);
        assert!(done.contains("(cut; the full answer is in delegation_get)"));
        let row = delegation_summary(&worker);
        assert_eq!(row["task_id"], "task-1");
        assert_eq!(row["kind"], "implement");
    }

    fn timed(at: &str, event: HarnessEvent) -> TimedEntry {
        TimedEntry {
            at: Some(at.into()),
            entry: TranscriptEntry::Harness(event),
        }
    }

    fn tool_call(at: &str, id: &str, name: &str) -> TimedEntry {
        timed(
            at,
            HarnessEvent::ItemStarted {
                id: id.into(),
                kind: ItemKind::ToolCall {
                    name: name.into(),
                    input: Value::Null,
                },
            },
        )
    }

    fn tool_result(at: &str, id: &str, output: &str) -> TimedEntry {
        timed(
            at,
            HarnessEvent::ItemCompleted {
                id: id.into(),
                output: output.into(),
                is_error: false,
            },
        )
    }

    #[test]
    fn history_anchors_follow_the_request_result_or_the_creation_time() {
        let entries = vec![
            TimedEntry {
                at: Some("2026-10-09T10:00:00Z".into()),
                entry: TranscriptEntry::UserPrompt("review it".into()),
            },
            tool_call(
                "2026-10-09T10:00:01Z",
                "t1",
                "mcp__gitterm_tasks__review_request",
            ),
            tool_result("2026-10-09T10:00:02Z", "t1", r#"{"delegation_id":"d-mcp"}"#),
            // A later delegation_get mentions the id again; the request
            // result is the place, and this tool is not a request.
            tool_call(
                "2026-10-09T10:05:00Z",
                "t2",
                "mcp__gitterm_tasks__delegation_get",
            ),
            tool_result("2026-10-09T10:05:01Z", "t2", r#"{"delegation_id":"d-mcp"}"#),
            timed(
                "2026-10-09T10:06:00Z",
                HarnessEvent::TextDelta("done".into()),
            ),
            TimedEntry {
                at: Some("2026-10-09T10:10:00Z".into()),
                entry: TranscriptEntry::UserPrompt("next".into()),
            },
        ];
        let delegations = vec![
            ("d-mcp".to_string(), "2026-10-09T10:00:01.500Z".to_string()),
            // Re-run from the page between the reply and the next prompt.
            (
                "d-page".to_string(),
                "2026-10-09T10:07:00+00:00".to_string(),
            ),
            // Newer than the whole transcript.
            ("d-late".to_string(), "2026-10-09T11:00:00Z".to_string()),
            ("d-bad".to_string(), "not a time".to_string()),
        ];
        assert_eq!(
            history_anchor_positions(&entries, &delegations),
            vec![
                (3, "d-mcp".to_string()),
                (6, "d-page".to_string()),
                (7, "d-late".to_string()),
            ]
        );
    }

    /// ACP histories carry no times, so only the request can place a card.
    #[test]
    fn history_anchors_know_how_each_provider_names_a_request() {
        let codex = r#"{"error":null,"result":{"_meta":null,"content":[{"type":"text","text":"{\"delegation_id\":\"d-1\"}"}]}}"#;
        let plain = r#"{"delegation_id":"d-1"}"#;
        for (name, output) in [
            ("mcp__gitterm_tasks__delegate_task", plain),
            ("gitterm_tasks: delegate_task", codex),
            ("mcp_gitterm-tasks_delegate_task", plain),
            ("gitterm_tasks_delegate_task", plain),
        ] {
            let mut entries = vec![
                tool_call("", "t1", name),
                tool_result("", "t1", output),
                timed("", HarnessEvent::TextDelta("started".into())),
            ];
            entries.iter_mut().for_each(|entry| entry.at = None);
            let placed = vec![(2, "d-1".to_string())];
            let roster = [("d-1".to_string(), "2026-10-09T10:00:00Z".to_string())];
            assert_eq!(
                history_anchor_positions(&entries, &roster),
                placed,
                "{name}"
            );
            // The history can arrive before the agent's roster.
            assert_eq!(history_anchor_positions(&entries, &[]), placed, "{name}");
        }
        for name in ["other: delegate_task", "gitterm_tasks: delegation_get"] {
            let entries = [
                tool_call("2026-10-09T10:00:00Z", "t1", name),
                tool_result("2026-10-09T10:00:01Z", "t1", codex),
            ];
            assert!(history_anchor_positions(&entries, &[]).is_empty(), "{name}");
        }
        let failed = codex.replace("null,\"result\"", "{\"message\":\"no\"},\"result\"");
        let entries = [
            tool_call("2026-10-09T10:00:00Z", "t1", "gitterm_tasks: delegate_task"),
            tool_result("2026-10-09T10:00:01Z", "t1", &failed),
        ];
        assert!(history_anchor_positions(&entries, &[]).is_empty());
    }

    #[test]
    fn history_anchors_skip_failed_requests_and_other_servers() {
        let entries = vec![
            tool_call("2026-10-09T10:00:00Z", "t1", "mcp__other__review_request"),
            tool_result("2026-10-09T10:00:01Z", "t1", "d-1"),
            tool_call(
                "2026-10-09T10:00:02Z",
                "t2",
                "mcp__gitterm_tasks__consult_request",
            ),
            timed(
                "2026-10-09T10:00:03Z",
                HarnessEvent::ItemCompleted {
                    id: "t2".into(),
                    output: "d-1 failed".into(),
                    is_error: true,
                },
            ),
        ];
        // Neither result places d-1, so its creation time does.
        let delegations = vec![("d-1".to_string(), "2026-10-09T10:00:00.500Z".to_string())];
        assert_eq!(
            history_anchor_positions(&entries, &delegations),
            vec![(1, "d-1".to_string())]
        );
    }

    /// A scratch layout for the target checks (TRU-212), all synthetic:
    /// `work/` is the workspace home (not a repo), `api/` a listed repo
    /// with a linked worktree `api-wt/`, `other/` a repo the workspace does
    /// not list, and `plain/` a folder outside git.
    struct Targets {
        root: tempfile::TempDir,
    }

    impl Targets {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            for dir in ["work/out", "api", "other", "plain"] {
                std::fs::create_dir_all(root.path().join(dir)).unwrap();
            }
            for repo in ["api", "other"] {
                let repo = root.path().join(repo);
                git(&repo, &["init", "-q", "-b", "main"]);
                std::fs::write(repo.join("README.md"), "scratch\n").unwrap();
                git(&repo, &["add", "."]);
                git(&repo, &["commit", "-q", "-m", "init"]);
            }
            let worktree = root.path().join("api-wt");
            git(
                &root.path().join("api"),
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feature",
                    worktree.to_str().unwrap(),
                ],
            );
            std::fs::create_dir_all(worktree.join("src")).unwrap();
            Self { root }
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.root.path().join(relative)
        }

        fn canonical(&self, relative: &str) -> PathBuf {
            std::fs::canonicalize(self.path(relative)).unwrap()
        }

        fn caller(&self) -> CallerTab {
            CallerTab {
                cwd: self.path("work"),
                home: self.path("work"),
                repos: vec![self.path("api")],
                ..caller()
            }
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = git_command()
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    }

    #[test]
    #[cfg(unix)]
    fn a_trailing_space_sibling_is_not_an_authorized_checkout() {
        let targets = Targets::new();
        let sibling = targets.path("api ");
        std::fs::create_dir(&sibling).unwrap();
        git(&sibling, &["init", "-q", "-b", "main"]);
        // Check the Git output itself as well as both authorization callers.
        assert_eq!(
            git_top_level("checkout", &sibling).unwrap(),
            targets.canonical("api ")
        );
        assert!(resolve_checkout("checkout", &sibling, &targets.caller()).is_err());
        assert!(resolve_add_dir(&sibling, &targets.caller()).is_err());
    }

    #[test]
    fn a_git_worktree_setting_cannot_authorize_an_outside_writable_folder() {
        let targets = Targets::new();
        let outside = targets.path("api-outside");
        // Win32 strips trailing spaces/dots: this portable fixture must not
        // alias the listed `api` directory before authorization is tested.
        assert!(!outside
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .ends_with([' ', '.']));
        std::fs::create_dir(&outside).unwrap();
        git(&outside, &["init", "-q", "-b", "main"]);
        let listed = targets.canonical("api");
        git(
            &outside,
            &["config", "core.worktree", listed.to_str().unwrap()],
        );
        assert_eq!(git_top_level("add_dirs entry", &outside).unwrap(), listed);
        assert!(resolve_checkout("checkout", &outside, &targets.caller()).is_err());
        let error = resolve_add_dir(&outside, &targets.caller()).unwrap_err();
        assert!(error.contains("add_dirs"), "{error}");
        assert!(error.contains("outside workspace"), "{error}");
        // Registered worktrees and their subfolders remain authorized.
        assert!(resolve_add_dir(&targets.path("api-wt/src"), &targets.caller()).is_ok());
    }

    #[test]
    fn hand_made_worktrees_of_listed_repos_are_authorized() {
        let targets = Targets::new();
        let repo = targets.path("api");
        let worktree = targets.path("api-manual");
        git(
            &repo,
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );
        std::fs::create_dir_all(worktree.join("src")).unwrap();

        assert_eq!(
            resolve_checkout("checkout", &worktree, &targets.caller()).unwrap(),
            targets.canonical("api-manual")
        );
        assert_eq!(
            resolve_add_dir(&worktree.join("src"), &targets.caller()).unwrap(),
            targets.canonical("api-manual/src")
        );
    }

    #[test]
    fn nul_worktree_records_preserve_paths_and_main_identity() {
        let main = std::env::temp_dir().join("main");
        let linked = std::env::temp_dir().join("linked\nworktree outside ");
        let text = format!(
            "worktree {}\0HEAD abc\0branch refs/heads/main\0\0worktree {}\0HEAD abc\0detached\0\0",
            main.display(),
            linked.display()
        );
        assert_eq!(
            parse_listed_worktrees(text.as_bytes()).unwrap(),
            vec![
                ListedWorktree {
                    path: main.clone(),
                    is_main: true
                },
                ListedWorktree {
                    path: linked.clone(),
                    is_main: false
                },
            ]
        );
        let text = format!(
            "worktree {}\0bare\0\0worktree {}\0prunable\0\0worktree {}\0prunable reason\0\0worktree {}\0detached\0\0",
            main.display(), main.display(), main.display(), linked.display()
        );
        assert_eq!(
            parse_listed_worktrees(text.as_bytes()).unwrap(),
            vec![ListedWorktree {
                path: linked,
                is_main: false
            }]
        );
    }

    #[test]
    fn malformed_worktree_records_are_refused() {
        let path = std::env::temp_dir().join("checkout");
        for text in [
            String::new(),
            format!("worktree {}\nHEAD abc\n\n", path.display()),
            "worktree relative\0\0".to_string(),
            format!("worktree {}\0HEAD abc\0", path.display()),
            format!(
                "worktree {}\0worktree {}\0\0",
                path.display(),
                path.display()
            ),
            "\0\0".to_string(),
        ] {
            assert!(parse_listed_worktrees(text.as_bytes()).is_err(), "{text:?}");
        }
        assert!(parse_listed_worktrees(b"worktree /bad-\xff\0\0").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn valid_worktrees_preserve_filename_whitespace() {
        let targets = Targets::new();
        for name in ["manual space ", "manual\t", "manual\r", "manual\n"] {
            let worktree = targets.path(name);
            git(
                &targets.path("api"),
                &["worktree", "add", "--detach", worktree.to_str().unwrap()],
            );
            assert_eq!(
                resolve_checkout("checkout", &worktree, &targets.caller()).unwrap(),
                std::fs::canonicalize(&worktree).unwrap()
            );
            assert!(resolve_add_dir(&worktree, &targets.caller()).is_ok());
        }
    }

    #[test]
    fn case_variant_git_metadata_remains_authorized_on_case_insensitive_volumes() {
        let targets = Targets::new();
        match std::fs::canonicalize(targets.path("API")) {
            Ok(path) => assert_eq!(path, targets.canonical("api")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping case-variant Git metadata: fixture volume is case-sensitive");
                return;
            }
            Err(error) => panic!("cannot probe fixture volume case sensitivity: {error}"),
        }

        for (from, to) in [
            ("api-wt/.git", "api-wt/.GIT"),
            ("api/.git/worktrees", "api/.git/WORKTREES"),
            ("api/.git", "api/.GIT"),
        ] {
            std::fs::rename(targets.path(from), targets.path(to)).unwrap();
            let worktree = targets.path("api-wt");
            assert_eq!(
                resolve_checkout("checkout", &worktree, &targets.caller()).unwrap(),
                targets.canonical("api-wt"),
                "after renaming {from} to {to}"
            );
            assert_eq!(
                resolve_add_dir(&worktree.join("src"), &targets.caller()).unwrap(),
                targets.canonical("api-wt/src"),
                "after renaming {from} to {to}"
            );
        }
    }

    #[test]
    fn relative_worktree_backlinks_and_the_main_checkout_remain_authorized() {
        let targets = Targets::new();
        let worktree = targets.path("api-wt");
        let admin = canonical_git_dir(&worktree, "--absolute-git-dir").unwrap();
        std::fs::write(admin.join("gitdir"), "../../../../api-wt/.git\n").unwrap();
        assert!(resolve_checkout("checkout", &worktree, &targets.caller()).is_ok());
        assert!(resolve_add_dir(&worktree.join("src"), &targets.caller()).is_ok());

        let caller = CallerTab {
            repos: vec![worktree],
            ..targets.caller()
        };
        assert_eq!(
            resolve_checkout("checkout", &targets.path("api"), &caller).unwrap(),
            targets.canonical("api")
        );
    }

    #[test]
    fn worktrees_of_unlisted_repos_are_not_authorized() {
        let targets = Targets::new();
        let worktree = targets.path("other-wt");
        git(
            &targets.path("other"),
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );

        assert!(resolve_checkout("checkout", &worktree, &targets.caller())
            .unwrap_err()
            .contains("outside workspace"));
        assert!(resolve_add_dir(&worktree, &targets.caller())
            .unwrap_err()
            .contains("outside workspace"));
    }

    #[test]
    #[cfg(unix)]
    fn newline_worktree_records_cannot_authorize_an_unlisted_repo() {
        let targets = Targets::new();
        let outside = targets.canonical("other");
        let worktree = targets.path(&format!("injected\nworktree {}", outside.display()));
        std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
        git(
            &targets.path("api"),
            &["worktree", "add", "--detach", worktree.to_str().unwrap()],
        );

        let checkout = resolve_checkout("checkout", &outside, &targets.caller());
        let writable = resolve_add_dir(&outside, &targets.caller());
        assert!(
            checkout.is_err() && writable.is_err(),
            "newline injection authorized an unlisted repo: {checkout:?}, {writable:?}"
        );
        // A newline is a legal Unix filename, not an authorization record.
        assert_eq!(
            resolve_checkout("checkout", &worktree, &targets.caller()).unwrap(),
            std::fs::canonicalize(&worktree).unwrap()
        );
        assert!(resolve_add_dir(&worktree, &targets.caller()).is_ok());
    }

    #[test]
    #[cfg(unix)]
    fn git_paths_with_invalid_utf8_are_not_lossily_authorized() {
        use std::os::unix::ffi::OsStrExt;

        let targets = Targets::new();
        let invalid = targets
            .root
            .path()
            .join(std::ffi::OsStr::from_bytes(b"api-\xff"));
        let output = git_command()
            .args(["config", "core.worktree"])
            .arg(&invalid)
            .current_dir(targets.path("api"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(git_stdout(&targets.path("api"), &["rev-parse", "--show-toplevel"]).is_err());
        let admin = git_stdout(
            &targets.path("api-wt"),
            &["rev-parse", "--absolute-git-dir"],
        )
        .unwrap();
        let mut backlink = invalid.as_os_str().as_bytes().to_vec();
        backlink.extend_from_slice(b"/.git\n");
        std::fs::write(Path::new(&admin).join("gitdir"), backlink).unwrap();
        assert!(listed_repo_worktrees(&targets.path("api")).is_err());
        assert!(resolve_checkout("checkout", &targets.path("api"), &targets.caller()).is_err());
        assert!(resolve_add_dir(&targets.path("api"), &targets.caller()).is_err());
    }

    #[test]
    fn a_stale_worktree_record_cannot_authorize_a_replacement_repo() {
        let targets = Targets::new();
        let stale = targets.path("api-wt");
        std::fs::rename(&stale, targets.path("api-moved")).unwrap();
        std::fs::rename(targets.path("other"), &stale).unwrap();
        // Git sees a .git entry and does not mark this registration prunable,
        // even though it now names a different repository.
        let output = git_command()
            .args(["worktree", "list", "--porcelain"])
            .current_dir(targets.path("api"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("prunable"));

        let checkout = resolve_checkout("checkout", &stale, &targets.caller());
        let writable = resolve_add_dir(&stale, &targets.caller());
        assert!(
            checkout.is_err() && writable.is_err(),
            "stale registration authorized a replacement repo: {checkout:?}, {writable:?}"
        );
        assert!(resolve_checkout("checkout", &targets.path("api"), &targets.caller()).is_ok());
    }

    #[test]
    fn a_stale_worktree_must_match_its_own_git_admin_directory() {
        let targets = Targets::new();
        let stale = targets.path("api-wt");
        std::fs::rename(&stale, targets.path("api-moved")).unwrap();
        let live = targets.path("api-live");
        git(
            &targets.path("api"),
            &["worktree", "add", "--detach", live.to_str().unwrap()],
        );
        std::fs::create_dir(&stale).unwrap();
        // Same common directory is insufficient: this .git file belongs to
        // another checkout, whose admin directory still points at `live`.
        std::fs::copy(live.join(".git"), stale.join(".git")).unwrap();
        let checkout = resolve_checkout("checkout", &stale, &targets.caller());
        let writable = resolve_add_dir(&stale, &targets.caller());
        assert!(
            checkout.is_err() && writable.is_err(),
            "stale registration accepted another checkout's admin: {checkout:?}, {writable:?}"
        );
        assert!(resolve_checkout("checkout", &live, &targets.caller()).is_ok());
        assert!(resolve_add_dir(&live, &targets.caller()).is_ok());
    }

    #[test]
    #[cfg(unix)]
    fn a_worktree_admin_container_cannot_escape_through_a_symlink() {
        let targets = Targets::new();
        let container = targets.path("api/.git/worktrees");
        let outside = targets.path("api-admin-outside");
        let worktree = targets.path("api-wt");
        let common = canonical_git_dir(&worktree, "--git-common-dir").unwrap();
        let admin = canonical_git_dir(&worktree, "--absolute-git-dir").unwrap();
        std::fs::rename(&container, &outside).unwrap();
        std::fs::write(
            outside.join(admin.file_name().unwrap()).join("commondir"),
            format!("{}\n", common.display()),
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, &container).unwrap();
        assert_eq!(
            canonical_git_dir(&worktree, "--git-common-dir").unwrap(),
            common
        );
        assert_eq!(
            git_top_level("worktree", &worktree).unwrap(),
            targets.canonical("api-wt")
        );
        assert!(resolve_checkout("checkout", &worktree, &targets.caller()).is_err());
        assert!(resolve_add_dir(&worktree.join("src"), &targets.caller()).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn a_stale_worktree_cannot_borrow_a_symlinked_git_file() {
        let targets = Targets::new();
        let stale = targets.path("api-wt");
        std::fs::rename(&stale, targets.path("api-moved")).unwrap();
        let live = targets.path("api-live");
        git(
            &targets.path("api"),
            &["worktree", "add", "--detach", live.to_str().unwrap()],
        );
        std::fs::create_dir(&stale).unwrap();
        std::os::unix::fs::symlink(live.join(".git"), stale.join(".git")).unwrap();
        let checkout = resolve_checkout("checkout", &stale, &targets.caller());
        let writable = resolve_add_dir(&stale, &targets.caller());
        assert!(
            checkout.is_err() && writable.is_err(),
            "stale registration accepted a symlinked .git: {checkout:?}, {writable:?}"
        );
    }

    #[test]
    fn a_stale_linked_worktree_cannot_borrow_the_main_git_directory() {
        let targets = Targets::new();
        let stale = targets.path("api-wt");
        std::fs::rename(&stale, targets.path("api-moved")).unwrap();
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(
            stale.join(".git"),
            format!("gitdir: {}\n", targets.canonical("api/.git").display()),
        )
        .unwrap();
        let checkout = resolve_checkout("checkout", &stale, &targets.caller());
        let writable = resolve_add_dir(&stale, &targets.caller());
        assert!(
            checkout.is_err() && writable.is_err(),
            "stale linked registration accepted main .git: {checkout:?}, {writable:?}"
        );
    }

    #[test]
    fn missing_and_prunable_worktree_paths_are_not_authorized() {
        let targets = Targets::new();
        let repo = targets.path("api");
        let missing = targets.path("api-missing");
        git(
            &repo,
            &["worktree", "add", "--detach", missing.to_str().unwrap()],
        );
        std::fs::remove_dir_all(&missing).unwrap();
        assert!(resolve_checkout("checkout", &missing, &targets.caller())
            .unwrap_err()
            .contains("does not exist"));
        // Recreating the directory leaves Git's worktree entry prunable. It
        // must not become trusted just because canonicalization succeeds.
        std::fs::create_dir(&missing).unwrap();

        let output = git_command()
            .args(["-C"])
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("prunable "));

        let listed = listed_repo_worktrees(&targets.canonical("api")).unwrap();
        assert!(!listed.iter().any(|worktree| worktree.path == missing));
        assert!(resolve_checkout("checkout", &missing, &targets.caller()).is_err());
    }

    #[test]
    fn targets_must_be_checkouts_the_workspace_knows() {
        let targets = Targets::new();
        let caller = targets.caller();

        // A worktree of a listed repo, from a folder inside it: its top level.
        assert_eq!(
            resolve_checkout("checkout", &targets.path("api-wt/src"), &caller).unwrap(),
            targets.canonical("api-wt")
        );
        // The listed repo itself.
        assert_eq!(
            resolve_checkout("checkout", &targets.path("api"), &caller).unwrap(),
            targets.canonical("api")
        );

        let refused = |path: &Path| resolve_checkout("checkout", path, &caller).unwrap_err();
        let outside = refused(&targets.path("other"));
        assert!(outside.contains("is outside workspace"), "{outside}");
        assert!(outside.contains("other"), "{outside}");
        let not_git = refused(&targets.path("plain"));
        assert!(not_git.contains("is not in a git work tree"), "{not_git}");
        let relative = refused(Path::new("api"));
        assert!(relative.contains("is not an absolute path"), "{relative}");
        let missing = refused(&targets.path("gone"));
        assert!(missing.contains("does not exist"), "{missing}");
        assert!(refused(Path::new("")).contains("is empty"));
        // The home is not a repo here, so it is no checkout either.
        assert!(refused(&targets.path("work")).contains("is not in a git work tree"));

        // Extra folders: the home and folders inside it count even outside
        // git; anything else follows the checkout rules.
        assert_eq!(
            resolve_add_dir(&targets.path("work/out"), &caller).unwrap(),
            targets.canonical("work/out")
        );
        assert_eq!(
            resolve_add_dir(&targets.path("api-wt/src"), &caller).unwrap(),
            targets.canonical("api-wt/src")
        );
        assert!(resolve_add_dir(&targets.path("other"), &caller)
            .unwrap_err()
            .contains("is outside workspace"));
        assert!(resolve_add_dir(&targets.path("plain"), &caller).is_err());

        // A home inside a larger repository does not bring that repository
        // in: neither the folder (whose top level is the outer repo) nor the
        // outer repo is a target, though the folder still takes add_dirs.
        let outer = targets.path("outer");
        std::fs::create_dir_all(outer.join("work/out")).unwrap();
        git(&outer, &["init", "-q", "-b", "main"]);
        std::fs::write(outer.join("notes.md"), "notes\n").unwrap();
        git(&outer, &["add", "."]);
        git(&outer, &["commit", "-q", "-m", "init"]);
        let nested = CallerTab {
            home: outer.join("work"),
            ..targets.caller()
        };
        for path in [outer.join("work"), outer.clone()] {
            let error = resolve_checkout("checkout", &path, &nested).unwrap_err();
            assert!(error.contains("is outside workspace"), "{error}");
        }
        assert!(resolve_add_dir(&outer.join("work/out"), &nested).is_ok());

        // resolve_targets replaces what the agent gave with what it checked.
        let mut options = requested_options(
            Some(&targets.path("api-wt/src")),
            &[targets.path("work/out"), targets.path("work/out")],
            Some(ReasoningEffort::High),
            Some(45),
        )
        .unwrap();
        resolve_targets(&mut options, &caller).unwrap();
        assert_eq!(options.checkout, Some(targets.canonical("api-wt")));
        assert_eq!(options.add_dirs, vec![targets.canonical("work/out")]);

        // A refused target is never replaced by the tab's checkout.
        let mut bad = requested_options(Some(&targets.path("other")), &[], None, None).unwrap();
        assert!(resolve_targets(&mut bad, &caller).is_err());
        let remote = CallerTab {
            remote: true,
            ..targets.caller()
        };
        let mut options =
            requested_options(Some(&targets.path("api-wt")), &[], None, None).unwrap();
        assert!(resolve_targets(&mut options, &remote)
            .unwrap_err()
            .contains("remote"));
    }

    #[test]
    fn requests_carry_targets_effort_and_time_limits() {
        let mut review = review_request(ReviewTargetKind::Uncommitted);
        review.checkout = Some(PathBuf::from("/repos/api-wt"));
        review.effort = Some(ReasoningEffort::Xhigh);
        review.time_limit_minutes = Some(45);
        let new = review_delegation(&review, &caller(), None, None).unwrap();
        assert_eq!(
            new.options,
            DelegationRunOptions {
                checkout: Some(PathBuf::from("/repos/api-wt")),
                add_dirs: Vec::new(),
                effort: Some(ReasoningEffort::Xhigh),
                time_limit_minutes: Some(45),
                user_model_choice: false,
            }
        );
        for minutes in [0, MAX_TIME_LIMIT_MINUTES + 1] {
            review.time_limit_minutes = Some(minutes);
            let error = review_delegation(&review, &caller(), None, None).unwrap_err();
            assert!(error.contains("time_limit_minutes"), "{error}");
        }

        let consult = consult_delegation(
            &ConsultDelegationRequest {
                brief: "Which crate owns the parser?".into(),
                checkout: Some(PathBuf::from("/repos/api")),
                effort: Some(ReasoningEffort::Low),
                ..Default::default()
            },
            &caller(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(consult.options.checkout, Some(PathBuf::from("/repos/api")));

        let request = |checkout: Option<&str>, repo: Option<&str>| WorkerTargetRequest {
            checkout: checkout.map(PathBuf::from),
            repo: repo.map(PathBuf::from),
            add_dirs: vec![PathBuf::from("/work/out")],
            time_limit_minutes: Some(40),
            ..Default::default()
        };
        let (place, options) = worker_targets(&request(Some("/repos/api-wt"), None)).unwrap();
        assert_eq!(place, WorkerPlace::Checkout(PathBuf::from("/repos/api-wt")));
        assert_eq!(options.checkout, Some(PathBuf::from("/repos/api-wt")));
        assert_eq!(options.add_dirs, vec![PathBuf::from("/work/out")]);
        assert_eq!(options.time_limit_minutes, Some(40));
        let (place, options) = worker_targets(&request(None, Some("/repos/api"))).unwrap();
        assert_eq!(place, WorkerPlace::Repository(PathBuf::from("/repos/api")));
        assert_eq!(options.checkout, None);
        assert_eq!(
            worker_targets(&request(None, None)).unwrap().0,
            WorkerPlace::TabRepository
        );
        assert!(worker_targets(&request(Some("/a"), Some("/b")))
            .unwrap_err()
            .contains("not both"));
        let mut based = request(Some("/repos/api-wt"), None);
        based.base_reference = Some("main".into());
        assert!(worker_targets(&based)
            .unwrap_err()
            .contains("base_reference"));
    }

    #[test]
    fn the_codex_command_line_runs_in_the_target_with_effort_and_a_limit() {
        let mut review = review_request(ReviewTargetKind::Uncommitted);
        review.effort = Some(ReasoningEffort::High);
        review.time_limit_minutes = Some(45);
        let mut new = review_delegation(&review, &caller(), None, None).unwrap();
        // What resolve_targets stored after the check.
        new.options.checkout = Some(PathBuf::from("/repos/api-wt"));
        let mut delegation = Delegation::new_requested(new, "t0");
        delegation.delegation_id = "d1".into();
        let run = codex_run(&delegation, Path::new("/cfg")).unwrap();
        assert_eq!(run.cwd, PathBuf::from("/repos/api-wt"));
        assert_eq!(run.effort, Some(ReasoningEffort::High));
        assert_eq!(
            run.time_limit,
            Some(std::time::Duration::from_secs(45 * 60))
        );
        let (args, stdin) = crate::codex_runner::codex_args(&run, Path::new("/cfg/d1.last.md"));
        let args: Vec<String> = args
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "exec",
                "review",
                "--uncommitted",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "model_reasoning_effort=\"high\"",
                "--json",
                "-o",
                "/cfg/d1.last.md"
            ]
        );
        assert_eq!(stdin, None);

        // Without a target the run stays in the tab's checkout.
        let plain = Delegation::new_requested(
            review_delegation(
                &review_request(ReviewTargetKind::Uncommitted),
                &caller(),
                None,
                None,
            )
            .unwrap(),
            "t0",
        );
        let run = codex_run(&plain, Path::new("/cfg")).unwrap();
        assert_eq!(run.cwd, PathBuf::from("/repo"));
        assert_eq!((run.effort, run.time_limit), (None, None));
    }

    #[test]
    fn a_time_limit_stop_is_reported_as_such() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(temp.path().join(crate::tasks::TASKS_FILE_NAME)).unwrap();
        let mut consult = consult_delegation(
            &ConsultDelegationRequest {
                brief: "Which crate owns the parser?".into(),
                time_limit_minutes: Some(30),
                ..Default::default()
            },
            &caller(),
            None,
            None,
        )
        .unwrap();
        consult.options.checkout = Some(PathBuf::from("/repos/api-wt"));
        let delegation = Delegation::new_requested(consult, "t0");
        let id = delegation.delegation_id.clone();
        store.insert_delegation(delegation).unwrap();
        let message = time_limit_message(30, Some(Path::new("/repos/api-wt")), false);
        assert_eq!(
            message,
            "Stopped at the time limit (30 minutes): GitTerm ended the Codex run; it did not \
             crash. Work so far is in /repos/api-wt."
        );
        store
            .stop_delegation_at_time_limit(&id, message.clone(), "t1")
            .unwrap();
        let stopped = store.delegation(&id).unwrap().clone();
        assert_eq!(stopped.status, DelegationStatus::Failed { message });
        assert_eq!(stopped.time_limit_reached_at.as_deref(), Some("t1"));
        let row = delegation_summary(&stopped);
        assert_eq!(row["outcome"], "stopped at the time limit");
        assert_eq!(row["checkout"], "/repos/api-wt");
        // Once stopped it cannot be stopped again.
        assert!(store
            .stop_delegation_at_time_limit(&id, "again".into(), "t2")
            .is_err());
        // It survives a reload, and an old record without the fields loads.
        let reloaded = TaskStore::load(temp.path().join(crate::tasks::TASKS_FILE_NAME)).unwrap();
        assert_eq!(
            reloaded.delegation(&id).unwrap().options.time_limit_minutes,
            Some(30)
        );
        assert!(time_limit_message(1, None, true)
            .starts_with("Stopped at the time limit (1 minute): GitTerm closed the worker's tab"));

        // The card names where it ran, after the model, and drops the
        // reviewed HEAD the page would compare with the tab's own.
        let mut card = stopped.clone();
        card.result = Some(DelegationResult {
            handoff: None,
            findings: None,
            reviewed: Some(ReviewedState {
                head: "0123456789abcdef".into(),
                dirty: false,
                target_description: "consult".into(),
            }),
        });
        let payload = card_payload(&card, None, false, None, Path::new("/cfg")).unwrap();
        assert_eq!(
            payload["delegation"]["child"]["model"],
            "default model · in api-wt"
        );
        let reviewed = &payload["delegation"]["result"]["reviewed"];
        assert!(reviewed.get("head").is_none());
        assert_eq!(reviewed["target_description"], "in api-wt at 0123456");
        // A run in the tab's own checkout is shown as before.
        let mut own = card.clone();
        own.options.checkout = None;
        let payload = card_payload(&own, None, false, None, Path::new("/cfg")).unwrap();
        assert!(payload["delegation"]["child"].get("model").is_none());
        assert_eq!(
            payload["delegation"]["result"]["reviewed"]["head"],
            "0123456789abcdef"
        );
    }
}
