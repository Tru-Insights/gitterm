//! Runtime ownership of workers. Persisted sessions never grant process authority.
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    time::Instant,
};

use super::{WorkerExit, WorkerId};
use crate::{
    limits::PlanLimitsState,
    plan_limits::Provider,
    session,
    task_host::TaskSessionLiveState,
    tasks::{HarnessConversationBackend, LaunchIdentity},
    workers::PromptWatch,
};

#[derive(Default)]
pub struct WorkersState {
    pub(super) launched: HashMap<String, Launched>,
    pub(super) exits: Option<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>>,
    pub(super) pending_exits: VecDeque<WorkerExit>,
    pub(super) guard_stops: HashMap<String, GuardStop>,
    pub(super) guard_rechecks: Vec<(String, String)>,
    pub(super) watchdog_poll: Option<Instant>,
    /// The same observations used by admission and periodic limit jobs.
    pub plan_limits: PlanLimitsState,
    pub(super) next_target: usize,
}

pub type GuardStopReply = tokio::sync::watch::Receiver<Option<Result<(), String>>>;

pub(super) struct GuardStop {
    pub(crate) job: tokio::task::JoinHandle<Result<(), String>>,
    pub(crate) reply: tokio::sync::watch::Sender<Option<Result<(), String>>>,
}

pub(super) struct Launched {
    pub task_id: String,
    pub cwd: PathBuf,
    pub id: WorkerId,
    pub target: session::Target,
    pub provider: Option<Provider>,
    pub backend: Option<HarnessConversationBackend>,
    pub live: Option<TaskSessionLiveState>,
    pub needs_input: bool,
    pub closing: bool,
    pub shutdown_refused: bool,
    pub exited: bool,
    pub identity: Option<LaunchIdentity>,
    pub identity_persisted: bool,
    pub guarded: bool,
    pub guarding_delegation: Option<String>,
    pub managed_acp: bool,
    pub acp_keep_open: bool,
    pub reported_final: bool,
    pub watchdog_reported: bool,
    pub prompt: PromptWatch,
}

impl Launched {
    pub fn worker(&self) -> crate::task_host::WorkerSession<'_> {
        crate::task_host::WorkerSession {
            task_id: Some(&self.task_id),
            task_session_id: self.target.task_session_id.as_deref(),
            closing: self.closing,
            shutdown_refused: self.shutdown_refused,
            live: self.live,
        }
    }
}

impl WorkersState {
    pub fn launch_identities(&self) -> impl Iterator<Item = (&str, &str, &LaunchIdentity)> {
        self.launched.iter().filter_map(|(session_id, worker)| {
            if worker.exited {
                return None;
            }
            let identity = worker.identity.as_ref()?;
            Some((worker.task_id.as_str(), session_id.as_str(), identity))
        })
    }

    pub fn session_states(&self) -> Vec<session::State> {
        self.launched
            .values()
            .map(|worker| session::State {
                target: worker.target.clone(),
                control: session::TurnControl::Terminal,
                task_live: worker.live.is_some(),
                last_tab: false,
            })
            .collect()
    }
    pub fn working_sessions(&self) -> Vec<String> {
        self.launched
            .values()
            .filter(|worker| worker.live == Some(TaskSessionLiveState::Working))
            .map(|worker| worker.target.session_uid.clone())
            .collect()
    }
    pub fn worker_id(&self, session: &str) -> Option<&str> {
        self.launched.get(session).map(|worker| worker.id.as_str())
    }
    pub fn live_task_caller(&self, session: &str) -> Option<&session::Target> {
        let worker = self.launched.get(session)?;
        (!worker.exited && !worker.closing).then_some(&worker.target)
    }
    pub fn needs_input(&self, session: &str) -> bool {
        self.launched
            .get(session)
            .is_some_and(|worker| worker.needs_input)
    }
    pub fn accept_worker_report(&mut self, session: &str, done: bool) {
        if let Some(worker) = self
            .launched
            .get_mut(session)
            .filter(|worker| worker.guarded)
        {
            worker.reported_final = true;
            worker.live = None;
            worker.needs_input = false;
        } else {
            self.worker_reported_live(session, done);
        }
    }

    pub fn worker_reported_live(&mut self, session: &str, done: bool) {
        if let Some(worker) = self.launched.get_mut(session) {
            if worker.reported_final {
                return;
            }
            worker.live = (!done).then_some(TaskSessionLiveState::AwaitingInput);
            if !done {
                worker.needs_input = true;
            }
        }
    }
    pub fn terminal_turn_ended(&mut self, task: &str, session: &str) -> bool {
        if let Some(worker) = self
            .launched
            .get_mut(session)
            .filter(|worker| worker.task_id == task && !worker.exited && !worker.reported_final)
        {
            worker.live = Some(TaskSessionLiveState::AwaitingInput);
            worker.needs_input = true;
            return true;
        }
        false
    }
}
