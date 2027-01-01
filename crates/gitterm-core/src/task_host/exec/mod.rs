//! GPUI-free task executor contracts (P3 S0). No timers, ingress, or processes
//! start here. S1/S2/S3 add inherent `Executor` impls in their own modules and
//! extend their own state files; only module registration belongs in this file.
use std::{future::Future, path::Path, pin::Pin, sync::Arc, time::Duration};

use super::{command::TerminalCommand, TaskHost};
use crate::delegation_state::Caller;
use crate::session;
use crate::tasks::model::LaunchIdentity;

mod delegate;
pub mod delivery;
mod delivery_state;
pub mod effects;
mod effects_state;
pub mod launch;
pub mod runs;
pub mod watchdogs;
mod workers_state;
pub use delivery_state::DeliveryState;
pub use effects_state::EffectsState;
pub use workers_state::{GuardStopReply, WorkersState};

pub type ExecFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;
/// Opaque agent PTY id, also accepted by the existing terminal attach bridge.
pub type WorkerId = String;
pub const WORKER_COLS: u16 = 200;
pub const WORKER_ROWS: u16 = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerState {
    Running,
    Exited { code: Option<i32> },
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerExit {
    pub id: WorkerId,
    pub session_id: String,
    pub code: Option<i32>,
}

/// Agent-owned workers; implementations must not depend on any window or view.
/// Snapshot methods do no blocking IO. Mutations may use a blocking pool.
pub trait WorkerTerminals: Send + Sync {
    /// Execute argv/env/cwd exactly as supplied (no extra shell interpolation).
    /// Associate the durable task-session id, allocate a fresh opaque PTY id,
    /// and start at 200x50 until an attach client resizes it. On error, clean up
    /// any partial child/PTY. Workers die with the owning agent in P3.
    fn spawn(&self, command: TerminalCommand, session_id: String) -> ExecFuture<'_, WorkerId>;
    /// Emulator-rendered visible screen AND retained scrollback, in display
    /// order, without ANSI escapes. Used by watchdogs, not the raw byte ring.
    /// An unknown id is an error; an exited worker retains its final snapshot.
    fn screen_text(&self, id: &str) -> Result<String, String>;
    /// Current child lifecycle; an unknown id is an error, never "exited".
    fn state(&self, id: &str) -> Result<WorkerState, String>;

    /// Guarded terminals keep their provider behind this gate until the launch
    /// and the caller registration are published.
    fn uses_worker_guard(&self) -> bool {
        false
    }
    fn admit_provider(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
    /// Prepare an owned stop future so the driver never waits under its executor lock.
    fn guarded_stop(
        &self,
        _id: &str,
        _identity: &LaunchIdentity,
    ) -> Result<ExecFuture<'static, ()>, String> {
        Err("worker terminals do not support guarded stops".into())
    }
    fn guarded_exit_receipt(
        &self,
        _session: &str,
    ) -> Result<Option<crate::tasks::WorkerExitReceipt>, String> {
        Ok(None)
    }
    fn consume_guarded_exit(&self, _session: &str) -> Result<(), String> {
        Ok(())
    }
    /// PID + birth captured at spawn, before reaping. None means no live child;
    /// a PID alone (or read from a stale file) never grants signal authority.
    fn child_identity(&self, id: &str) -> Result<Option<LaunchIdentity>, String>;
    /// Write terminal input verbatim, preserving newlines and caller-supplied
    /// submission keystrokes (e.g. carriage return). Adds no Enter or paste
    /// wrappers; the executor supplies any bracketed-paste framing it needs.
    /// Reject missing/exited workers and surface write failures.
    fn paste<'a>(&'a self, id: &'a str, text: &'a str) -> ExecFuture<'a, ()>;
    /// Verify id + expected birth identity, TERM the owned process group, wait
    /// grace, then KILL only if still owned. Recheck identity before EACH signal;
    /// never signal a reused PID/group, and reap before completing. Already
    /// reaped is success; identity mismatch is an error. Must not block a UI or
    /// async runtime thread during grace. Never select processes by name.
    fn terminate<'a>(
        &'a self,
        id: &'a str,
        expected: &'a LaunchIdentity,
        grace: Duration,
    ) -> ExecFuture<'a, ()>;
    /// Take the sole lossless exit receiver before spawning. Exactly one event
    /// per successfully spawned worker, including exits before spawn returns.
    /// A second take is an error. Channel closes when the terminal owner stops.
    fn take_exit_events(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>, String>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryChatState {
    /// The recipient is temporarily unable to admit this sink's deliveries.
    pub busy: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryRequest {
    /// Stable UUID across retries and reconnects.
    pub id: String,
    pub session_uid: String,
    pub prompt: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryStatus {
    Delivered,
    /// Busy, pane app closed, not Ready, or outcome unknown after link loss.
    Held,
    /// Terminal rejection: guarantees nothing was submitted.
    Failed {
        detail: String,
    },
}

/// Route by session_uid, never a frontend tab id. Agent chats use the in-process
/// P2 id log; pane chats use DeliverToPane/PaneDeliveryResult on the fenced link.
pub trait DeliverySink: Send + Sync {
    /// Snapshot of a currently authorized chat. None = unavailable (including
    /// app closed/not Ready), so hold delivery. Stale link registrations grant
    /// no authority. Busy chats hold until a later tick/turn end.
    fn chat_state(&self, session_uid: &str) -> Result<Option<DeliveryChatState>, String>;
    /// Look up a durable terminal receipt by delivery UUID, including after a
    /// restart. None means no terminal receipt, NOT proof of no submission.
    /// Retain terminal ids at least seven days, as in P2.
    fn receipt(&self, id: &str) -> Result<Option<DeliveryStatus>, String>;
    /// Submit at most once for this UUID. Persist terminal receipts before
    /// reporting them; a repeated id returns the same result. Agent chats route
    /// in-process, panes over the Ready-fenced link. Busy/app closed/link loss
    /// returns Held, never Failed. Retry unknown outcomes with the SAME id.
    /// Errors carry operation context and never authorize a new delivery id.
    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus>;
}

/// Fresh caller facts: the only source of delegation/worker authority for the
/// executor (the shell reads these from its open panes). S5 implements it over
/// the agent's live chat registry (agent chats in-process) plus the chats the
/// app reports on the Ready-fenced link (PaneChat gains the CallerTab fields
/// additively in S5/S6). Every call is a new snapshot, never a cache: the
/// executor calls `caller` before and after each async check, exactly where
/// the shell re-resolves its pane, and a closed, revoked or re-incarnated chat
/// must then fail or return a different `Caller` (workspace_uid / target).
/// No facts are ever derived from a persisted session uid alone.
pub trait CallerFacts: Send + Sync {
    /// Catalog facts for an open calling chat. Unknown, closed, app-not-Ready
    /// or remote-unsupported is an error carrying the reason.
    fn caller(&self, session_uid: &str) -> Result<Caller, String>;
    /// Explicit ingress can validate filesystem grants off the runtime thread.
    fn authorize_caller<'a>(&'a self, session_uid: &'a str) -> ExecFuture<'a, Caller> {
        Box::pin(async move { self.caller(session_uid) })
    }
    /// Bind a task MCP request to its catalog workspace and ACP generation, if any.
    fn authorize_task_caller<'a>(
        &'a self,
        session_uid: &'a str,
    ) -> ExecFuture<'a, (Caller, Option<crate::task_mcp::TaskCallerAdmission>)> {
        Box::pin(async move {
            self.authorize_caller(session_uid)
                .await
                .map(|caller| (caller, None))
        })
    }
    /// ACP transport negotiation can precede provider identity confirmation.
    fn authorize_transport<'a>(&'a self, _session_uid: &'a str) -> ExecFuture<'a, ()> {
        Box::pin(async { Err("no pending transport registration".into()) })
    }
    /// Batch live identity lookup for tools that join chat and task sessions.
    fn open_chat_callers(&self) -> Vec<Caller> {
        self.chat_sessions()
            .into_iter()
            .filter_map(|session| self.caller(&session.target.session_uid).ok())
            .collect()
    }
    /// The live caller whose identity must survive an asynchronous task check.
    fn task_caller_guard(&self, _caller: Option<&str>) -> Result<Option<Caller>, String> {
        Ok(None)
    }
    /// Catalog identity of the workspace granting the task's repository.
    /// Called on a blocking thread because grants may contain symlinks.
    fn task_workspace_uid(
        &self,
        _caller: Option<&str>,
        _name: &str,
        _repository: &Path,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// `session::State` of every open non-worker chat (agent chats and
    /// app-reported pane chats). Worker sessions come from `WorkersState`.
    fn chat_sessions(&self) -> Vec<session::State>;
    fn task_chat_sessions(&self, task: &str) -> Vec<session::State> {
        self.chat_sessions()
            .into_iter()
            .filter(|state| state.target.task_id.as_deref() == Some(task))
            .collect()
    }
    /// The owning agent supplies its immutable workspace document after activation.
    fn workspace_document(
        &self,
    ) -> Option<Result<Arc<crate::workspace_config::WorkspacesFile>, String>> {
        #[cfg(test)]
        {
            Some(Ok(Arc::new(Default::default())))
        }
        #[cfg(not(test))]
        {
            None
        }
    }
    /// The open sessions the task tools list (the shell's `labelled_panes`):
    /// label already resolved (folder name once read, else title) and whether
    /// a frontend shows it as active. Agent chats have no window, so they are
    /// never active; frontend panes arrive on the link. With no frontend
    /// linked the true answer is the agent chats alone, not a fallback.
    fn open_sessions(&self) -> Vec<super::OpenSession> {
        Vec::new()
    }
}

/// Shared authority and independent slice state. Constructing this value has no
/// side effects; S5 owns the task lock, runtime, shutdown barrier and ingress.
/// Slice modules extend these states in separate files, without restructuring
/// this skeleton or introducing frontend handles.
pub struct Executor<W: WorkerTerminals, D: DeliverySink> {
    pub host: TaskHost,
    task_store_root: std::path::PathBuf,
    default_worktree_root: std::path::PathBuf,
    pub terminals: W,
    pub sink: D,
    pub callers: Arc<dyn CallerFacts>,
    pub effects: EffectsState,
    pub workers: WorkersState,
    pub delivery: DeliveryState,
}
impl<W: WorkerTerminals, D: DeliverySink> Executor<W, D> {
    pub fn new(
        host: TaskHost,
        terminals: W,
        sink: D,
        callers: Arc<dyn CallerFacts>,
        task_store_root: &std::path::Path,
        default_worktree_root: std::path::PathBuf,
    ) -> Self {
        let effects = EffectsState {
            preview: host.services().preview_scope(),
            fixtures: host.services().fixture_roots().to_vec(),
            ..Default::default()
        };
        Self {
            task_store_root: task_store_root.into(),
            default_worktree_root,
            host,
            terminals,
            sink,
            callers,
            effects,
            workers: WorkersState::default(),
            delivery: DeliveryState::default(),
        }
    }

    pub fn check_worktree_cleanup(&self, task_id: &str) -> Result<(), String> {
        if self.effects.worktree_cleanups.contains(task_id) {
            return Err("Wait for this task's worktree cleanup to finish".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
