//! Agent task owner. The kernel leases outlive ingress and the worker barrier.
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock, Weak,
    },
    time::Duration,
};

use gitterm_core::{
    delegation_state::Caller,
    delegations::CallerTab,
    preview::service::ServiceContext,
    session,
    task_commands::runtime::command_channel,
    task_host::{exec::*, TaskHost},
    task_mcp::{TaskControlOperation, TaskControlSender, TaskMcpConnection},
    tasks::{TaskStore, WorkerRecoveryEvidence, WorkerRecoveryTarget},
};
use serde_json::Value;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};
use tonic::Status;

use super::{
    claude_chats::DeliveryAdmission,
    local_host::LocalHost,
    protocol::v6::{HostActionRequest, SubsystemStatus, TaskWorkerRow, WatchTasksEvent},
    sessions::SessionManager,
    task_executor::ActionRequest,
    task_store_handoff::TaskLeases,
    worker_recovery::{self, RecoveryCheck},
    worker_terminals::AgentWorkerTerminals,
};

pub(super) type AgentExecutor = Executor<AgentWorkerTerminals, WorkerResultSink>;
const CRASH_MARKER: &str = ".task-host-running";

mod durable_changes;
pub(super) mod progress;
#[cfg(target_os = "macos")]
mod snapshot_maintenance;
#[cfg(target_os = "macos")]
mod transfer;

type RecoveryKey = (String, Option<String>, Option<String>);
type SweptRecovery = (
    Vec<(RecoveryCheck, Duration)>,
    Vec<(WorkerRecoveryTarget, WorkerRecoveryEvidence)>,
);

#[derive(Default)]
struct RecoverySchedule {
    deadlines: BTreeMap<(Instant, RecoveryKey), (RecoveryCheck, Duration)>,
    scheduled: HashMap<RecoveryKey, Instant>,
}

impl RecoverySchedule {
    fn key(target: &WorkerRecoveryTarget) -> RecoveryKey {
        (
            target.task_id.clone(),
            target.session_id.clone(),
            target.delegation_id.clone(),
        )
    }

    fn schedule(&mut self, at: Instant, check: RecoveryCheck, delay: Duration) {
        let key = Self::key(&check.target);
        if let std::collections::hash_map::Entry::Vacant(slot) = self.scheduled.entry(key.clone()) {
            slot.insert(at);
            self.deadlines.insert((at, key), (check, delay));
        }
    }

    fn retry(&mut self, now: Instant, check: RecoveryCheck, delay: Duration) {
        let next = (delay * 2).clamp(Duration::from_secs(2), Duration::from_secs(60));
        self.schedule(now + next, check, next);
    }

    async fn wait(&self) {
        match self.deadlines.first_key_value() {
            Some(((at, _), _)) => tokio::time::sleep_until(*at).await,
            None => std::future::pending().await,
        }
    }

    fn take_due(&mut self, now: Instant) -> Vec<(RecoveryCheck, Duration)> {
        let mut due = Vec::new();
        while self
            .deadlines
            .first_key_value()
            .is_some_and(|((at, _), _)| *at <= now)
        {
            let ((_, key), check) = self.deadlines.pop_first().expect("due recovery");
            self.scheduled.remove(&key);
            due.push(check);
        }
        due
    }

    fn take(&mut self, target: &WorkerRecoveryTarget) -> Option<(RecoveryCheck, Duration)> {
        let key = Self::key(target);
        let at = self.scheduled.remove(&key)?;
        self.deadlines.remove(&(at, key))
    }

    async fn sweep(
        executor: &tokio::sync::Mutex<AgentExecutor>,
        receipt_root: &Path,
        checks: Vec<(RecoveryCheck, Duration)>,
        allow_stop: bool,
    ) -> Result<SweptRecovery, String> {
        let prepared = {
            let exec = executor.lock().await;
            let store = exec
                .host
                .store()
                .as_ref()
                .ok_or("Task store is unavailable")?;
            checks
                .into_iter()
                .filter_map(|(check, delay)| {
                    let (log_failures, owns_guard) = check.prepare(store, false)?;
                    Some((check, delay, (log_failures, owns_guard && allow_stop)))
                })
                .collect::<Vec<_>>()
        };
        if prepared.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let receipts = receipt_root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let mut checks = Vec::with_capacity(prepared.len());
            let mut observed = Vec::with_capacity(prepared.len());
            for (mut check, delay, options) in prepared {
                let evidence = check.sweep(&receipts, options);
                observed.push((check.target.clone(), evidence));
                checks.push((check, delay));
            }
            (checks, observed)
        })
        .await
        .map_err(|error| error.to_string())
    }

    async fn finish_sweep(
        &mut self,
        executor: &tokio::sync::Mutex<AgentExecutor>,
        receipt_root: &Path,
        leases: &TaskLeases,
        (checks, observed): SweptRecovery,
    ) -> Result<bool, String> {
        if observed.is_empty() {
            return Ok(false);
        }
        let mut exec = executor.lock().await;
        let store = exec
            .host
            .store_mut()
            .as_mut()
            .ok_or("Task store is unavailable")?;
        let result = worker_recovery::commit_observations(
            store,
            &observed,
            receipt_root,
            leases,
            false,
            None,
        );
        let now = Instant::now();
        let mut drained = false;
        for ((check, delay), (target, evidence)) in checks.into_iter().zip(&observed) {
            // A guard exit may have requested the same recheck during the sweep.
            // Carry the completed check's grace and backoff state forward.
            self.take(target);
            if result.is_err() || worker_recovery::needs_recheck(store, target, evidence) {
                self.retry(now, check, delay);
            }
            if matches!(evidence, WorkerRecoveryEvidence::Drained(_))
                && store.worker_recovery_exit_recorded(target)
            {
                drained = true;
            }
        }
        for (target, _) in &observed {
            if let Some(session) = target.session_id.as_deref() {
                exec.forget_drained_worker(&target.task_id, session);
            }
        }
        result.map(|()| drained)
    }

    async fn finish_background(
        &mut self,
        executor: &tokio::sync::Mutex<AgentExecutor>,
        receipts: &Path,
        leases: &TaskLeases,
        result: Result<Result<SweptRecovery, String>, tokio::task::JoinError>,
    ) {
        let result = match result {
            Ok(Ok(swept)) => self
                .finish_sweep(executor, receipts, leases, swept)
                .await
                .map(|_| ()),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = result {
            eprintln!("[agent] recheck worker recovery: {error}");
        }
    }

    async fn release_folder(
        &mut self,
        executor: &tokio::sync::Mutex<AgentExecutor>,
        receipts: &Path,
        leases: &TaskLeases,
        request: super::protocol::v6::ReleaseWorkerFolderAction,
    ) -> Result<Value, String> {
        use gitterm_core::tasks::WorkerRecoveryFence;
        if !request.attested_safe {
            return Err("Release folder requires the local owner's safety attestation".into());
        }
        let fence: WorkerRecoveryFence = serde_json::from_str(&request.recovery_fence_json)
            .map_err(|error| format!("Decode worker recovery fence: {error}"))?;
        let target = {
            let exec = executor.lock().await;
            let store = exec
                .host
                .store()
                .as_ref()
                .ok_or("Task store is unavailable")?;
            store
                .get(&request.task_id)
                .filter(|task| {
                    task.updated_at == request.expected_task_updated_at
                        && task.worktree.path.as_deref()
                            == Some(Path::new(&request.expected_worktree))
                })
                .and_then(|_| store.worker_recovery_target_for_fence(&request.task_id, &fence))
        };
        if let Some(target) = target {
            let due = self
                .take(&target)
                .unwrap_or_else(|| (RecoveryCheck::new(target, true), Duration::ZERO));
            let swept = Self::sweep(executor, receipts, vec![due], false).await?;
            if self.finish_sweep(executor, receipts, leases, swept).await? {
                return Ok(serde_json::json!({"changed":true,"disposition":"drained"}));
            }
        }
        super::task_panel::release_worker_folder(executor, request, fence).await
    }
}

#[derive(Debug)]
pub enum TaskHostStartError {
    Ownership(String),
    LockBusy { message: String, desktop: bool },
    McpStartup(String),
}

impl From<String> for TaskHostStartError {
    fn from(error: String) -> Self {
        Self::Ownership(error)
    }
}

impl std::fmt::Display for TaskHostStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ownership(error) | Self::McpStartup(error) => f.write_str(error),
            Self::LockBusy { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for TaskHostStartError {}

pub(super) fn subsystem(name: &str, reason: &str, error: &str) -> SubsystemStatus {
    SubsystemStatus {
        name: name.into(),
        ready: reason.is_empty(),
        reason: reason.into(),
        error: error.into(),
    }
}

pub(super) fn task_subsystems(reason: &str, error: &str) -> Vec<SubsystemStatus> {
    [
        "tasks",
        "prs",
        "facts",
        "plan_limits",
        "browser",
        "task_mcp",
        "browser_mcp",
    ]
    .into_iter()
    .map(|name| subsystem(name, reason, error))
    .collect()
}

fn mcp_status(snapshots: &watch::Sender<WatchTasksEvent>, status: SubsystemStatus) {
    snapshots.send_if_modified(|event| {
        let Some(current) = event
            .subsystems
            .iter_mut()
            .find(|row| row.name == status.name)
        else {
            return false;
        };
        if *current == status {
            return false;
        }
        *current = status;
        event.revision += 1;
        true
    });
}

pub struct AgentTaskHost {
    #[cfg(target_os = "macos")]
    worker_index: Arc<super::server::worker_summaries::watch::WorkerIndex>,
    #[cfg(target_os = "macos")]
    attention: Option<Arc<super::attention_service::AttentionHub>>,
    executor: Arc<tokio::sync::Mutex<AgentExecutor>>,
    progress: Arc<progress::Inbox>,
    #[cfg(target_os = "macos")]
    presence: Arc<super::task_presence::Hub>,
    prs: RwLock<Arc<gitterm_core::work::pr_watch::LivePrs>>,
    pr_runtime: Mutex<Option<PrRuntime>>,
    pr_commands: tokio::sync::RwLock<()>,
    commands: TaskControlSender,
    actions: mpsc::UnboundedSender<ActionRequest>,
    #[cfg(target_os = "macos")]
    worktree_actions: mpsc::Sender<super::repo_feed::actions::WorktreeJob>,
    lock: Mutex<Option<Arc<TaskLeases>>>,
    marker: PathBuf,
    local: Weak<LocalHost>,
    runtime: Mutex<Vec<tokio::task::JoinHandle<Result<(), String>>>>,
    connection: Mutex<Option<TaskMcpConnection>>,
    snapshots: watch::Sender<WatchTasksEvent>,
    durable_changes: Arc<durable_changes::Changes>,
    prs_stream: Arc<super::pr_stream::PrStream>,
    legacy_prs: watch::Sender<Option<Arc<String>>>,
    browser: RwLock<Option<super::browser_host::BrowserHost>>,
    browser_root: RwLock<PathBuf>,
    #[cfg(target_os = "macos")]
    browser_restart: BrowserRestart,
    #[cfg(target_os = "macos")]
    transfer: Arc<tokio::sync::Mutex<()>>,
    #[cfg(target_os = "macos")]
    pr_index_hold: Mutex<Option<gitterm_core::work::pr_watch::BackgroundIndexHold>>,
    stopped: tokio_util::sync::CancellationToken,
    #[cfg(target_os = "macos")]
    update_drain: Arc<AtomicBool>,
    #[cfg(test)]
    pub(super) activity_enumerations: std::sync::atomic::AtomicUsize,
}

struct PrRuntime {
    #[cfg(target_os = "macos")]
    find: Arc<gitterm_core::find::publication::Publication>,
    cancel: tokio_util::sync::CancellationToken,
    job: tokio::task::JoinHandle<Result<(), String>>,
}

fn pr_home() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        dirs::home_dir()
    }
}

#[cfg(target_os = "macos")]
struct BrowserRestart {
    address: std::net::SocketAddr,
    token: String,
    services: Arc<ServiceContext>,
    callers: Arc<AgentCallerFacts>,
    ready: Arc<AtomicBool>,
}

impl AgentTaskHost {
    /// Busy/live ownership is a refusal. Both leases survive the worker barrier.
    pub fn start(
        root: &Path,
        agent_root: &Path,
        sessions: Arc<SessionManager>,
        local: &Arc<LocalHost>,
    ) -> Result<Arc<Self>, TaskHostStartError> {
        #[cfg(target_os = "macos")]
        {
            let (work, browser) = super::stage6::startup_roots(root, agent_root)?;
            Self::start_with_roots(
                root,
                agent_root,
                (&work, &browser),
                sessions,
                local,
                None,
                pr_home(),
            )
        }
        #[cfg(not(target_os = "macos"))]
        Self::start_with_roots(
            root,
            agent_root,
            (root, root),
            sessions,
            local,
            None,
            pr_home(),
        )
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn start_find_fixture(
        source: &Path,
        root: &Path,
        home: PathBuf,
        local: &Arc<LocalHost>,
    ) -> Result<Arc<Self>, TaskHostStartError> {
        Self::start_with_roots(
            source,
            root,
            (source, source),
            Arc::new(SessionManager::default()),
            local,
            None,
            Some(home),
        )
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn hold_fixture_executor(
        &self,
    ) -> tokio::sync::OwnedMutexGuard<AgentExecutor> {
        self.executor.clone().lock_owned().await
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn wait_for_fixture_task_request(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.commands.pending_reply_count() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture task request never queued");
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn wait_for_fixture_chat(&self, id: &str) {
        let (source, _) = self.find_source().unwrap();
        let mut updates = source.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            updates.wait_for(|snapshot| snapshot.position_by_id(id).is_some()),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "fixture Find row {id} never published: {:?}",
                self.prs().read(|snapshot| snapshot.error.clone())
            )
        })
        .unwrap();
    }

    #[cfg(unix)]
    pub(super) fn start_preview(
        desktop_root: &Path,
        agent_root: &Path,
        sessions: Arc<SessionManager>,
        local: &Arc<LocalHost>,
        services: ServiceContext,
    ) -> Result<Arc<Self>, TaskHostStartError> {
        Self::start_with_roots(
            desktop_root,
            agent_root,
            (agent_root, agent_root),
            sessions,
            local,
            Some(services),
            None,
        )
    }

    fn start_with_roots(
        root: &Path,
        agent_root: &Path,
        (work_root, browser_root): (&Path, &Path),
        sessions: Arc<SessionManager>,
        local: &Arc<LocalHost>,
        preview_services: Option<ServiceContext>,
        pr_home: Option<PathBuf>,
    ) -> Result<Arc<Self>, TaskHostStartError> {
        let preview = preview_services.is_some();
        #[cfg(target_os = "macos")]
        let browser_moving = !preview && super::stage6::browser_is_staged(agent_root)?;
        #[cfg(not(target_os = "macos"))]
        let browser_moving = false;
        let prepare_listeners = || {
            use gitterm_core::loopback::{ListenerBind, ListenerReservation};
            if preview {
                let reserve = || {
                    ListenerReservation::reserve(ListenerBind::LoopbackEphemeral)
                        .map_err(|error| TaskHostStartError::McpStartup(error.to_string()))
                };
                return Ok((reserve()?, reserve()?));
            }
            let config =
                super::config::AgentConfigFile::load_from_path(&agent_root.join("config.json"))
                    .map_err(TaskHostStartError::McpStartup)?
                    .unwrap_or_default();
            let (task, browser) = config
                .mcp_addresses()
                .map_err(TaskHostStartError::McpStartup)?;
            #[cfg(test)]
            let binds = (
                config.task_mcp_bind_addr.as_ref().map_or(
                    gitterm_core::loopback::ListenerBind::LoopbackEphemeral,
                    |_| gitterm_core::loopback::ListenerBind::Addr(task),
                ),
                config.browser_mcp_bind_addr.as_ref().map_or(
                    gitterm_core::loopback::ListenerBind::LoopbackEphemeral,
                    |_| gitterm_core::loopback::ListenerBind::Addr(browser),
                ),
            );
            #[cfg(not(test))]
            let binds = (
                gitterm_core::loopback::ListenerBind::Addr(task),
                gitterm_core::loopback::ListenerBind::Addr(browser),
            );
            let bind = |kind, address: gitterm_core::loopback::ListenerBind| {
                gitterm_core::loopback::ListenerReservation::reserve(address).map_err(|e| {
                    TaskHostStartError::McpStartup(format!(
                        "bind agent {kind} MCP {address:?}: {e}"
                    ))
                })
            };
            Ok((bind("task", binds.0)?, bind("browser", binds.1)?))
        };
        let (mut lock, mut store, (task_listener, browser_listener)) =
            TaskLeases::open(root, agent_root, prepare_listeners, |store, active| {
                if preview {
                    Ok(())
                } else {
                    refuse_live_launches(store, active)
                }
            })?;
        let recovery_notice = lock.recovery_notice.take();
        let task_store_path = store.path().to_path_buf();
        let wire_store_path = task_store_path
            .to_str()
            .ok_or_else(|| "Agent task store path is not UTF-8".to_string())?
            .to_owned();
        let tokens = super::mcp_credentials::Tokens::load_or_create(agent_root)
            .map_err(TaskHostStartError::McpStartup)?;
        let services = match preview_services {
            Some(services) => services,
            None => ServiceContext::production(root, format!("agent-{}", std::process::id()))
                .map_err(|e| e.to_string())?,
        };
        let (commands, mut input) = command_channel();
        let token = tokens.task;
        let task_bind_error = task_listener.error().map(str::to_owned);
        let browser_bind_error = browser_listener.error().map(str::to_owned);
        #[cfg(target_os = "macos")]
        let browser_address = browser_listener.address();
        let (connection, mcp) = gitterm_core::task_mcp::prepare_reserved(
            task_listener,
            token.clone(),
            commands.clone(),
            gitterm_browser::browser_control::html_preview_runner_in(&services),
            super::config::AGENT_VERSION,
        )
        .map_err(|e| TaskHostStartError::McpStartup(format!("prepare agent task MCP: {e}")))?;
        let services = Arc::new(services);
        let prepared_browser = gitterm_browser::browser_mcp::prepare_scoped_reserved(
            services.clone(),
            browser_root,
            browser_listener,
            tokens.browser.clone(),
            super::config::AGENT_VERSION,
        )
        .map_err(|e| TaskHostStartError::McpStartup(format!("prepare agent browser MCP: {e}")))?;
        let marker = agent_root.join(CRASH_MARKER);
        if marker
            .try_exists()
            .map_err(|e| format!("inspect task crash marker: {e}"))?
        {
            eprintln!(
                "[agent] prior task host stopped uncleanly; reconciling without PID adoption"
            );
        }
        // Publish before restore: a failed restore must retain recovery evidence.
        super::local_host::atomic_write(&marker, b"agent task host running\n")?;
        let receipt_root = agent_root.join("worker-exit-receipts");
        let activity = sessions.activity.clone();
        #[cfg(test)]
        let mut terminals = AgentWorkerTerminals::new(sessions);
        #[cfg(not(test))]
        let mut terminals = if preview {
            AgentWorkerTerminals::new(sessions)
        } else {
            AgentWorkerTerminals::with_guard(sessions, agent_root)?
        };
        let progress = local.task_progress().clone();
        #[cfg(target_os = "macos")]
        progress.install_runtime();
        if !preview {
            terminals.install_progress(progress.clone());
        }
        let mut recovery = RecoverySchedule::default();
        if !preview {
            let checks = store
                .worker_recovery_targets()
                .into_iter()
                .map(|target| RecoveryCheck::new(target, true))
                .collect();
            let pending =
                worker_recovery::reconcile(&mut store, checks, &receipt_root, &lock, true)?;
            let now = Instant::now();
            for check in pending {
                recovery.retry(now, check, Duration::ZERO);
            }
            if let Err(error) = super::worker_recovery::sweep_orphan_receipts(&store, &receipt_root)
            {
                eprintln!("[agent] sweep worker receipts: {error}");
            }
        }
        let queue = if !preview
            && store
                .tasks()
                .iter()
                .any(|task| task.lifecycle == gitterm_core::tasks::TaskLifecycle::Queued)
        {
            let settings = super::task_executor::read_settings(root)?;
            gitterm_core::task_host::restore_task_launch_queue(&mut store, &settings.agent_presets)
                .map_err(|error| format!("Restore queued workers: {error}"))?
        } else {
            Vec::new()
        };
        let callers = Arc::new(AgentCallerFacts::new(Arc::downgrade(local)));
        let mut task_host = TaskHost::new(
            Some(store),
            services.as_ref().clone(),
            commands.clone(),
            root,
            work_root,
        );
        task_host.restore_launch_queue(queue);
        let mut executor = Executor::new(
            task_host,
            terminals,
            WorkerResultSink(AgentDeliverySink(Arc::downgrade(local))),
            callers.clone(),
            lock.destination().root(),
            root.join("worktrees"),
        );
        if !preview {
            executor.initialize_workers()?;
        }
        #[cfg(not(test))]
        let pr_client: gitterm_core::work::pr_watch::ClientFactory =
            Arc::new(|| Ok(Box::new(gitterm_core::work::pr_live::Gh::new()?)));
        #[cfg(test)]
        let pr_client: gitterm_core::work::pr_watch::ClientFactory =
            Arc::new(|| Err("PR client not supplied by test".into()));
        #[cfg(target_os = "macos")]
        let local_services = services.clone();
        #[cfg(target_os = "macos")]
        if let Some(home) = &pr_home {
            local.watch_codex_sessions(home);
        }
        let prs = gitterm_core::work::pr_watch::LivePrs::new(
            work_root.to_path_buf(),
            task_store_path,
            services,
            pr_home,
            pr_client,
        );
        #[cfg(target_os = "macos")]
        let prs = if let Some(catalog) = local.workspace_catalog().cloned() {
            prs.with_catalog_source(move || {
                catalog
                    .snapshot()
                    .and_then(|snapshot| snapshot.task_workspaces.clone())
                    .map_err(|error| format!("workspace catalog unavailable: {error:?}"))
            })
        } else {
            prs
        };
        #[cfg(not(target_os = "macos"))]
        let prs = watch_legacy_workspaces(prs, root);
        #[cfg(target_os = "macos")]
        let attention = local.attention().filter(|_| !preview).cloned();
        let durable_changes = Arc::new(durable_changes::Changes::default());
        if let Some(store) = executor.host.store_mut().as_mut() {
            // The PR feed installs the base observer. Add the other consumers after it.
            prs.use_committed_tasks(store);
            durable_changes.seed(store.revision());
            let changes = Arc::downgrade(&durable_changes);
            store.add_commit_observer(move |store, tasks, delegations| {
                if let Some(changes) = changes.upgrade() {
                    changes.committed(store, tasks, delegations);
                }
            });
            if !preview {
                progress.reset_tasks();
                progress.task_commits(store, 0..store.tasks().len());
                let progress = progress.clone();
                store.add_commit_observer(move |store, tasks, _| {
                    if !tasks.is_empty() {
                        progress.task_commits(store, tasks.iter().copied());
                    }
                });
            }
            #[cfg(target_os = "macos")]
            if let Some(attention) = &attention {
                attention.task_commits(store, [], [], true);
                let attention = Arc::downgrade(attention);
                store.add_commit_observer(move |store, tasks, delegations| {
                    if let Some(attention) = attention.upgrade() {
                        attention.task_commits(
                            store,
                            tasks.iter().copied(),
                            delegations.iter().copied(),
                            false,
                        );
                    }
                });
            }
        }
        #[cfg(target_os = "macos")]
        let presence = {
            let presence = Arc::new(super::task_presence::Hub::default());
            let store = executor
                .host
                .store_mut()
                .as_mut()
                .expect("task store loaded");
            presence.seed(store);
            let observed = Arc::downgrade(&presence);
            store.add_commit_observer(move |store, tasks, _| {
                if let Some(presence) = observed.upgrade() {
                    presence.committed(store, tasks);
                }
            });
            presence
        };
        #[cfg(target_os = "macos")]
        let worker_index = {
            let store = executor
                .host
                .store_mut()
                .as_mut()
                .expect("task store loaded");
            let index = super::server::worker_summaries::watch::WorkerIndex::new(store);
            let observed = Arc::downgrade(&index);
            store.add_commit_observer(move |store, tasks, delegations| {
                if let Some(index) = observed.upgrade() {
                    index.update(
                        store,
                        tasks.iter().copied(),
                        delegations.iter().copied(),
                        false,
                    );
                }
            });
            index
        };
        let prs = Arc::new(prs);
        executor.effects.prs = Some(prs.clone());
        let executor = Arc::new(tokio::sync::Mutex::new(executor));
        let (actions, mut action_rx) = mpsc::unbounded_channel();
        #[cfg(target_os = "macos")]
        let (worktree_actions, mut worktree_rx) = mpsc::channel(16);
        #[cfg(not(target_os = "macos"))]
        let mut worktree_rx = mpsc::channel::<()>(1).1;
        let (events, mut event_rx) = mpsc::unbounded_channel();
        local.install_task_events(Some(events));
        let (snapshots, _) = watch::channel(WatchTasksEvent {
            revision: 1,
            workers: Vec::new(),
            pr_watch_json: None,
            store_path: wire_store_path,
            store_revision: 0,
            subsystems: task_subsystems("", ""),
            task_progress: None,
            task_presence: None,
            durable_changes: None,
            archive_busy_task_ids: Vec::new(),
            queued_limit_labels: Default::default(),
            queued_delegation_limit_labels: Default::default(),
        });
        for (name, error) in [
            ("task_mcp", task_bind_error.as_deref()),
            ("browser_mcp", browser_bind_error.as_deref()),
        ] {
            if let Some(error) = error {
                mcp_status(&snapshots, subsystem(name, "port_in_use", error));
            }
        }
        let task_ready = Arc::new(AtomicBool::new(task_bind_error.is_none()));
        let browser_ready = Arc::new(AtomicBool::new(
            !browser_moving && browser_bind_error.is_none(),
        ));
        let inputs = super::task_executor::LaunchInputs::new(
            root,
            &connection,
            &prepared_browser.0,
            task_ready.clone(),
            browser_ready.clone(),
        )?;
        let browser = if browser_moving {
            for name in ["browser", "browser_mcp"] {
                mcp_status(
                    &snapshots,
                    subsystem(name, "moving_data", "Finish moving browser data"),
                );
            }
            None
        } else {
            Some(start_browser(
                &executor,
                callers.clone(),
                Arc::downgrade(local),
                prepared_browser,
                snapshots.clone(),
                browser_ready.clone(),
            )?)
        };
        let task_descriptor = super::mcp_proxy::OwnedTasks {
            url: connection.endpoint().into(),
            token,
            callers: callers.clone(),
            proxy_admissions: connection.proxy_admissions(),
        };
        if task_bind_error.is_none() {
            local.install_tasks(Some(task_descriptor.clone()));
        }
        let owner = Arc::new(Self {
            #[cfg(target_os = "macos")]
            worker_index,
            #[cfg(target_os = "macos")]
            attention,
            executor: executor.clone(),
            progress,
            #[cfg(target_os = "macos")]
            presence,
            prs: RwLock::new(prs.clone()),
            pr_runtime: Mutex::new(None),
            pr_commands: tokio::sync::RwLock::new(()),
            commands,
            actions,
            #[cfg(target_os = "macos")]
            worktree_actions,
            lock: Mutex::new(Some(Arc::new(lock))),
            marker,
            local: Arc::downgrade(local),
            runtime: Mutex::new(Vec::new()),
            connection: Mutex::new(Some(connection)),
            snapshots,
            prs_stream: Arc::default(),
            durable_changes,
            legacy_prs: watch::channel(None).0,
            browser: RwLock::new(browser),
            browser_root: RwLock::new(browser_root.to_owned()),
            #[cfg(target_os = "macos")]
            browser_restart: BrowserRestart {
                address: browser_address,
                token: tokens.browser,
                services: local_services,
                callers,
                ready: browser_ready,
            },
            #[cfg(target_os = "macos")]
            transfer: Arc::default(),
            #[cfg(target_os = "macos")]
            pr_index_hold: Mutex::new(None),
            stopped: tokio_util::sync::CancellationToken::new(),
            #[cfg(target_os = "macos")]
            update_drain: Arc::default(),
            #[cfg(test)]
            activity_enumerations: Default::default(),
        });
        {
            let mut exec = owner.executor.try_lock().expect("new executor");
            if let Some(store) = exec.host.store_mut().as_mut() {
                // Commit observers receive stable slots for just the rows
                // that were written. Seed membership once when this owner starts.
                let mut active = Mutex::new(
                    store
                        .delegations()
                        .iter()
                        .enumerate()
                        .filter_map(|(slot, row)| row.status.is_active().then_some(slot))
                        .collect::<HashSet<_>>(),
                );
                let activity = activity.clone();
                activity.delegations_changed(active.get_mut().unwrap().len());
                store.add_commit_observer(move |store, _, rows| {
                    if rows.is_empty() {
                        return;
                    }
                    let mut active = active.lock().unwrap();
                    for &slot in rows {
                        if store.delegations()[slot].status.is_active() {
                            active.insert(slot);
                        } else {
                            active.remove(&slot);
                        }
                    }
                    activity.delegations_changed(active.len());
                });
            }
            owner.publish(&exec);
        }
        let weak = Arc::downgrade(&owner);
        if !preview {
            let progress = owner.progress.clone();
            let stopped = owner.stopped.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        _ = stopped.cancelled() => break,
                        _ = progress.wait() => progress.flush(),
                    }
                }
            });
        }
        let driver_lock = owner.lock.lock().unwrap().as_ref().unwrap().clone();
        #[cfg(target_os = "macos")]
        let chat_jobs = Arc::new(tokio::sync::Semaphore::new(2));
        #[cfg(target_os = "macos")]
        let chat_callers = task_descriptor.callers.clone();
        #[cfg(target_os = "macos")]
        let update_drain = owner.update_drain.clone();
        let driver = tokio::spawn(async move {
            let lock = driver_lock;
            let mut recovery_job: Option<(tokio::task::JoinHandle<_>, _)> = None;
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            let mut delivery = tokio::time::interval(delivery::DELIVERY_POLL);
            let mut runs = super::task_executor::Runs::new(activity.clone());
            let mut publishes = super::task_panel::Publishes::default();
            let mut cleanups = super::task_panel::Cleanups::default();
            #[cfg(target_os = "macos")]
            let mut worktree_actions = super::repo_feed::actions::WorktreeActions::default();
            loop {
                tokio::select! {
                    envelope = input.recv() => {
                        let Some(envelope) = envelope else { break };
                        #[cfg(target_os = "macos")]
                        if matches!(envelope.operation, TaskControlOperation::ChatList(_) | TaskControlOperation::ChatRead(_)) {
                            if let Some(owner) = weak.upgrade() {
                                super::chat_tools::dispatch(
                                    envelope, &owner, &executor, &chat_callers, &chat_jobs,
                                );
                            } else {
                                envelope.reply.send(Err("Chat tools are unavailable".into()));
                            }
                            continue;
                        }
                        use gitterm_core::preview::service::{classify_operation, preview_notice, Access};
                        let class = classify_operation(&envelope.operation);
                        if preview && !matches!(envelope.operation, TaskControlOperation::Create(_))
                            && class.access != Access::Read
                        {
                            envelope.reply.send(Err(preview_notice(class.label)));
                            continue;
                        }
                        let _launch = if class.access == Access::Process {
                            let Some(launch) = activity.admit_task_work() else {
                                envelope.reply.send(Err("Agent updating".into()));
                                continue;
                            };
                            Some(launch)
                        } else {
                            None
                        };
                        let mut exec = executor.lock().await;
                        super::task_executor::dispatch(
                            &mut exec, envelope, &inputs, &mut runs,
                            #[cfg(target_os = "macos")]
                            &worktree_actions,
                        ).await;
                    }
                    Some(request) = action_rx.recv() => {
                        use super::protocol::v6::host_action_request::Action;
                        let (action, conversation, reply) = match request {
                            ActionRequest::Host(action, conversation, reply) => (action, conversation, reply),
                            #[cfg(target_os = "macos")]
                            ActionRequest::ArchiveOldWorkers(reply) => {
                                use super::task_panel::AutomaticArchiveError;

                                if reply.is_closed() {
                                    continue;
                                }
                                let result = if preview {
                                    Err(AutomaticArchiveError::Other("Automatic worker archive requires the local owner".into()))
                                } else if let Some(_work) = activity.admit_task_work() {
                                    let archive_executor = executor.clone();
                                    let result = tokio::task::spawn_blocking(move || {
                                        super::task_panel::archive_old_workers(&mut archive_executor.blocking_lock())
                                    }).await.map_err(|_| AutomaticArchiveError::Other("archive executor failed".into())).and_then(|result| result);
                                    if let Ok(count @ 1..) = result {
                                        eprintln!("[tasks] Automatically archived {count} stopped workers");
                                        let exec = executor.lock().await;
                                        if let Some(owner) = weak.upgrade() {
                                            owner.publish(&exec);
                                        }
                                    }
                                    result
                                } else {
                                    Err(AutomaticArchiveError::Updating)
                                };
                                let _ = reply.send(result);
                                continue;
                            }
                        };
                        let Some(work) = activity.admit_task_work() else {
                            let _ = reply.send(Err("Agent updating".into()));
                            continue;
                        };
                        if let Some(Action::ReleaseWorkerFolder(request)) = action.action {
                            if let Some((job, _recovery_work)) = recovery_job.take() {
                                recovery.finish_background(&executor, &receipt_root, &lock, job.await).await;
                            }
                            let result = recovery.release_folder(&executor, &receipt_root, &lock, request).await;
                            let _ = reply.send(result);
                            let exec = executor.lock().await;
                            if let Some(owner) = weak.upgrade() {
                                owner.publish(&exec);
                            }
                            continue;
                        }
                        if let Some(Action::ArchiveFinishedTasks(request)) = action.action {
                            #[cfg(target_os = "macos")]
                            let result = {
                                let executor = executor.clone();
                                tokio::task::spawn_blocking(move || {
                                    super::task_panel::archive_finished(&mut executor.blocking_lock(), request)
                                }).await.map_err(|error| format!("Archive tasks: {error}")).and_then(|result| result)
                            };
                            #[cfg(not(target_os = "macos"))]
                            let result = {
                                let _ = request;
                                Err("Archive Finished requires a Mac agent".into())
                            };
                            let _ = reply.send(result);
                            let exec = executor.lock().await;
                            if let Some(owner) = weak.upgrade() {
                                owner.publish(&exec);
                            }
                            continue;
                        }
                        let mut exec = executor.lock().await;
                        match action.action {
                            Some(Action::PublishTask(action)) => publishes.start(&exec, action, reply, work),
                            Some(Action::CleanupTaskWorktree(ref cleanup)) if publishes.busy(&cleanup.task_id) => {
                                let _ = reply.send(Err("Wait for this task's publish to finish before cleaning up its worktree".into()));
                            }
                            Some(Action::CleanupTaskWorktree(action)) => cleanups.start(&mut exec, action, reply, work),
                            Some(Action::InspectTaskWorktree(action)) => match super::task_panel::inspect_worktree(&exec, &action.task_id, &action.expected_worktree) {
                                Ok(job) => {
                                    tokio::spawn(async move { let _ = reply.send(job.await); });
                                }
                                Err(error) => { let _ = reply.send(Err(error)); }
                            },
                            _ => {
                                let result = super::task_executor::action(&mut exec, action, conversation.map(|fact| *fact), &inputs, &mut runs).await;
                                use super::task_executor::ActionResult;
                                match result {
                                    Ok(result @ ActionResult::GuardStops(_)) => {
                                        tokio::spawn(async move {
                                            let _ = reply.send(ActionResult::reply(Ok(result)).await);
                                        });
                                    }
                                    Ok(ActionResult::Ready(value)) => { let _ = reply.send(Ok(value)); }
                                    Err(error) => { let _ = reply.send(Err(error)); }
                                }
                            }
                        }
                    }
                    Some(worktree_action) = worktree_rx.recv() => {
                        #[cfg(target_os = "macos")]
                        {
                            match activity.admit_task_work() {
                                Some(work) => worktree_actions.start(&*executor.lock().await, worktree_action, work),
                                None => worktree_action.refuse_for_update(),
                            }
                        }
                        #[cfg(not(target_os = "macos"))]
                        let () = worktree_action;
                    }
                    Some(event) = async {
                        #[cfg(target_os = "macos")]
                        { worktree_actions.next().await }
                        #[cfg(not(target_os = "macos"))]
                        { std::future::pending::<Option<()>>().await }
                    } => {
                        #[cfg(target_os = "macos")]
                        worktree_actions.finish(&mut *executor.lock().await, event);
                        #[cfg(not(target_os = "macos"))]
                        let () = event;
                    }
                    Some(state) = event_rx.recv(), if !preview => {
                        let mut exec = executor.lock().await;
                        super::task_executor::chat_state(&mut exec, state).await;
                    }
                    Some(event) = runs.events.recv() => {
                        let mut exec = executor.lock().await;
                        runs.event(&mut exec, event, &inputs).await;
                    }
                    Some(event) = publishes.next() => {
                        let mut exec = executor.lock().await;
                        publishes.finish(&mut exec, event);
                    }
                    Some(event) = cleanups.next() => {
                        let mut exec = executor.lock().await;
                        cleanups.finish(&mut exec, event, false);
                    }
                    _ = tick.tick(), if !preview => {
                        let mut exec = executor.lock().await;
                        super::task_executor::tick(&mut exec, &inputs, &mut runs).await;
                        for target in exec.take_worker_guard_rechecks() {
                            recovery.schedule(Instant::now(), RecoveryCheck::new(target, false), Duration::ZERO);
                        }
                    }
                    _ = recovery.wait(), if recovery_job.is_none() => {
                        let due = recovery.take_due(Instant::now());
                        let receipts = receipt_root.clone();
                        let executor = executor.clone();
                        let Some(work) = activity.admit_task_work() else { continue };
                        let job = tokio::spawn(async move {
                            RecoverySchedule::sweep(&executor, &receipts, due, true).await
                        });
                        recovery_job = Some((job, work));
                        continue;
                    }
                    result = async { (&mut recovery_job.as_mut().expect("active recovery sweep").0).await }, if recovery_job.is_some() => {
                        let _work = recovery_job.take();
                        recovery.finish_background(&executor, &receipt_root, &lock, result).await;
                    }
                    _ = delivery.tick(), if !preview => {
                        let mut exec = executor.lock().await;
                        super::task_executor::deliver(&mut exec, &inputs).await;
                    }
                }
                let exec = executor.lock().await;
                if let Some(owner) = weak.upgrade() {
                    owner.publish(&exec);
                } else {
                    break;
                }
            }
            if let Some((job, _work)) = recovery_job {
                recovery
                    .finish_background(&executor, &receipt_root, &lock, job.await)
                    .await;
            }
            // Also covers an owner dropped without the explicit clean barrier:
            // detached runtime drains accepted IO and reaps before unlocking.
            #[cfg(target_os = "macos")]
            let updating = update_drain.load(Ordering::Acquire);
            #[cfg(not(target_os = "macos"))]
            let updating = false;
            executor.lock().await.stop_effects();
            let drain_publishes = async {
                let work = async {
                    while let Some(event) = publishes.next().await {
                        let mut exec = executor.lock().await;
                        publishes.finish(&mut exec, event);
                    }
                };
                if updating {
                    work.await;
                } else if tokio::time::timeout(Duration::from_secs(5), work)
                    .await
                    .is_err()
                {
                    publishes.stop_waiting();
                }
            };
            let drain_cleanups = async {
                while let Some(event) = cleanups.next().await {
                    let mut exec = executor.lock().await;
                    cleanups.finish(&mut exec, event, true);
                }
            };
            let drain_worktrees = async {
                #[cfg(target_os = "macos")]
                while let Some(event) = worktree_actions.next().await {
                    worktree_actions.finish(&mut *executor.lock().await, event);
                }
            };
            let (runs_drained, (), (), ()) = tokio::join!(
                async {
                    if updating {
                        let ids = runs.shutdown_for_update().await;
                        let executor = executor.clone();
                        tokio::task::spawn_blocking(move || {
                            executor.blocking_lock().interrupt_runs_for_update(&ids)
                        })
                        .await
                        .map_err(|error| format!("record interrupted runs: {error}"))??;
                    } else {
                        runs.shutdown().await;
                    }
                    Ok::<(), String>(())
                },
                drain_publishes,
                drain_cleanups,
                drain_worktrees
            );
            runs_drained?;
            let mut exec = executor.lock().await;
            if let Err(error) = exec.terminals.shutdown().await {
                eprintln!("[agent] task shutdown failed; retaining ownership: {error}");
                std::mem::forget(lock);
                return Err(error);
            }
            exec.drain_worker_exits().map(|_| ())
        });
        let mcp_snapshots = owner.snapshots.clone();
        let mcp_local = Arc::downgrade(local);
        let mcp_stopped = owner.stopped.clone();
        let mcp = tokio::spawn(async move {
            if let Err(error) = mcp
                .run_when_ready(|| {
                    if mcp_stopped.is_cancelled() {
                        return;
                    }
                    if let Some(local) = mcp_local.upgrade() {
                        local.install_tasks(Some(task_descriptor));
                    }
                    task_ready.store(true, Ordering::Release);
                    mcp_status(&mcp_snapshots, subsystem("task_mcp", "", ""));
                })
                .await
            {
                task_ready.store(false, Ordering::Release);
                if let Some(local) = mcp_local.upgrade() {
                    local.install_tasks(None);
                }
                mcp_status(&mcp_snapshots, subsystem("task_mcp", "unavailable", &error));
                eprintln!("[agent] task MCP stopped: {error}");
            }
            Ok(())
        });
        if !preview {
            owner.launch_prs(prs, root.to_path_buf());
        }
        local.install_task_owner(&owner);
        owner.runtime.lock().unwrap().extend([driver, mcp]);
        if let Some(notice) = recovery_notice {
            local.set_task_recovery_notice(notice);
        }
        Ok(owner)
    }

    pub(super) fn readiness(&self) -> Vec<SubsystemStatus> {
        self.snapshots.borrow().subsystems.clone()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn find_source(
        &self,
    ) -> Option<(
        Arc<gitterm_core::find::publication::Publication>,
        tokio_util::sync::CancellationToken,
    )> {
        self.pr_runtime
            .lock()
            .unwrap()
            .as_ref()
            .map(|runtime| (runtime.find.clone(), runtime.cancel.clone()))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn chat_tools_local(&self) -> Option<Arc<LocalHost>> {
        self.local.upgrade()
    }

    fn prs(&self) -> Arc<gitterm_core::work::pr_watch::LivePrs> {
        self.prs.read().unwrap().clone()
    }

    fn launch_prs(&self, live: Arc<gitterm_core::work::pr_watch::LivePrs>, settings_root: PathBuf) {
        let cancel = self.stopped.child_token();
        #[cfg(target_os = "macos")]
        let find = live.find_publication();
        let job = tokio::spawn(super::pr_watch::run(
            live,
            self.local.clone(),
            self.legacy_prs.clone(),
            cancel.clone(),
            settings_root,
            self.prs_stream.clone(),
        ));
        *self.pr_runtime.lock().unwrap() = Some(PrRuntime {
            #[cfg(target_os = "macos")]
            find,
            cancel,
            job,
        });
    }

    pub(super) fn browser_connection(
        &self,
    ) -> Option<Arc<gitterm_browser::browser_mcp::BrowserMcpConnection>> {
        self.browser
            .read()
            .unwrap()
            .as_ref()
            .map(|browser| browser.connection.clone())
    }

    async fn stop_prs(&self) -> Result<(), String> {
        let running = self.pr_runtime.lock().unwrap().take();
        if let Some(running) = running {
            running.cancel.cancel();
            self.prs().stop_requests();
            running
                .job
                .await
                .map_err(|error| format!("Join PR owner: {error}"))??;
        }
        Ok(())
    }

    pub fn recordings_dir(&self) -> PathBuf {
        self.browser_root.read().unwrap().join("recordings")
    }

    #[cfg(target_os = "macos")]
    pub(super) fn worker_index(&self) -> &Arc<super::server::worker_summaries::watch::WorkerIndex> {
        &self.worker_index
    }

    #[cfg(target_os = "macos")]
    pub(super) fn worker_index_stopped(&self) -> tokio_util::sync::CancellationToken {
        self.stopped.clone()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn work_task_view(&self) -> Option<Arc<TaskStore>> {
        self.presence.store_view()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn work_task_changes(
        &self,
        previous: u64,
        next: u64,
    ) -> Option<super::protocol::v6::TaskDurableChanges> {
        self.durable_changes.since(previous, next)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn work_task_updates(&self) -> watch::Receiver<WatchTasksEvent> {
        self.snapshots.subscribe()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn work_facts_stream(&self) -> Arc<super::pr_stream::PrStream> {
        self.prs_stream.clone()
    }

    pub(super) fn task_store_path(&self) -> PathBuf {
        PathBuf::from(&self.snapshots.borrow().store_path)
    }

    pub(super) fn chat_facts_dir(&self) -> PathBuf {
        gitterm_core::chat_facts::facts_dir(&self.prs().root)
    }

    pub(super) fn watch_prs(
        &self,
        request: super::protocol::v6::WatchPrsRequest,
    ) -> tokio_stream::wrappers::ReceiverStream<Result<super::protocol::v6::WatchPrsEvent, Status>>
    {
        self.prs_stream.watch(request, self.stopped.clone())
    }

    pub(super) async fn plan_limits(
        &self,
    ) -> Result<super::protocol::v6::GetPlanLimitsResponse, serde_json::Error> {
        let file = self
            .executor
            .lock()
            .await
            .workers
            .plan_limits
            .file()
            .clone();
        let report =
            gitterm_core::plan_limits::evaluate_policy(&file, chrono::Utc::now().timestamp())
                .report;
        Ok(super::protocol::v6::GetPlanLimitsResponse {
            file_json: serde_json::to_string(&file)?,
            report_json: serde_json::to_string(&report)?,
        })
    }

    pub async fn browser_ui(
        &self,
        request: gitterm_browser::browser_mcp::BrowserUiRequest,
    ) -> Result<gitterm_browser::browser_mcp::BrowserUiResponse, String> {
        use gitterm_browser::browser_mcp::{BrowserSnapshotMode, BrowserUiRequest};
        if let BrowserUiRequest::Snapshot {
            callers,
            link_generation,
            mode,
            ..
        } = &request
        {
            let local = self.local.upgrade().ok_or("browser owner stopped")?;
            if *mode == BrowserSnapshotMode::Display {
                local.require_browser_link(link_generation)?;
            } else {
                local.set_browser_callers(callers, link_generation)?;
            }
        }
        self.browser_connection()
            .ok_or("The browser is unavailable while its data is moving")?
            .desktop(request)
            .await
    }

    #[cfg(target_os = "macos")]
    pub(super) fn content_task_checkout(
        &self,
        task_id: &str,
        workspace: &gitterm_core::workspace_config::WorkspaceConfig<String>,
        legacy_ambiguous: impl FnOnce(&Path) -> bool,
    ) -> Option<PathBuf> {
        use gitterm_core::tasks::{ExecutorTarget, TaskWorktreeState, WorkspaceLocationIdentity};

        let (directory, checkout, common, legacy) = {
            let exec = self.executor.blocking_lock();
            if !self.owns_tasks() {
                return None;
            }
            let task = exec.host.store().as_ref()?.get(task_id)?;
            let WorkspaceLocationIdentity::Local { directory } = &task.workspace.location else {
                return None;
            };
            let legacy = task.workspace_uid.is_none();
            let same_workspace = if legacy {
                task.workspace.name == workspace.name
            } else {
                task.workspace_uid == workspace.workspace_uid
            };
            if !same_workspace
                || task.executor != ExecutorTarget::Local
                || task.archived_at.is_some()
                || task.worktree.state != TaskWorktreeState::Ready
            {
                return None;
            }
            (
                directory.clone(),
                task.worktree.path.clone()?,
                task.repository.common_dir.clone(),
                legacy,
            )
        };
        // Tasks record the owning repository directory. Verify its grant and
        // the live Git registration outside the executor lock.
        let directory = directory.canonicalize().ok()?;
        if !super::server::GitTermAgentService::checkout_grants(workspace).contains(&directory) {
            return None;
        }
        if legacy && legacy_ambiguous(&directory) {
            return None;
        }
        let checkout = checkout.canonicalize().ok()?;
        let repository = git2::Repository::open(&checkout).ok()?;
        if repository.workdir()?.canonicalize().ok()? != checkout {
            return None;
        }
        let common = common.canonicalize().ok()?;
        if repository.is_worktree() {
            let main = git2::Repository::open(&common).ok()?;
            let name = repository.path().file_name()?.to_str()?;
            let registered = main.find_worktree(name).ok()?;
            registered.validate().ok()?;
            (registered.path().canonicalize().ok()? == checkout).then_some(checkout)
        } else {
            (repository.path().canonicalize().ok()? == common).then_some(checkout)
        }
    }

    pub fn owns_tasks(&self) -> bool {
        self.lock.lock().unwrap().is_some()
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn catalog_worker_identities(
        &self,
    ) -> std::collections::HashSet<crate::iced_retirement::OwnedWorker> {
        let executor = self.executor.lock().await;
        if !self.owns_tasks() {
            return Default::default();
        }
        executor
            .workers
            .launch_identities()
            .map(
                |(task_id, session_id, identity)| crate::iced_retirement::OwnedWorker {
                    task_id: task_id.to_owned(),
                    session_id: session_id.to_owned(),
                    pid: identity.pid,
                    birth: identity.birth.clone(),
                },
            )
            .collect()
    }

    /// Read under the same lock as launches and completions, never a stale UI snapshot.
    pub async fn task_activity(&self) -> u64 {
        #[cfg(test)]
        self.activity_enumerations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let exec = self.executor.lock().await;
        if !self.owns_tasks() {
            return 0;
        }
        activity_count(
            exec.terminals
                .ids()
                .iter()
                .map(|id| exec.terminals.state(id)),
            exec.active_run_count(),
            exec.host
                .store()
                .iter()
                .flat_map(|store| store.delegations())
                .map(|d| &d.status),
        )
    }

    pub(super) async fn has_active_work(&self) -> bool {
        let exec = self.executor.lock().await;
        exec.active_run_count() > 0
            || live_workers(
                exec.terminals
                    .ids()
                    .iter()
                    .map(|id| exec.terminals.state(id)),
            ) > 0
    }

    pub async fn control(
        &self,
        caller: Option<String>,
        operation: TaskControlOperation,
    ) -> Result<Value, String> {
        self.commands.dispatch(operation, caller).await
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)]
    pub(super) fn watch_presence(
        &self,
        scope: super::task_presence::Scope,
    ) -> Result<tokio_stream::wrappers::ReceiverStream<Result<WatchTasksEvent, Status>>, Status>
    {
        self.presence.watch(scope, self.stopped.clone())
    }

    #[allow(clippy::result_large_err)]
    pub fn watch(
        &self,
        options: super::protocol::v6::WatchTasksRequest,
        mut phone: watch::Receiver<SubsystemStatus>,
        mut ranking: Option<watch::Receiver<SubsystemStatus>>,
    ) -> tokio_stream::wrappers::ReceiverStream<Result<WatchTasksEvent, Status>> {
        let mut legacy = (!options.pr_deltas).then(|| {
            let receiver = self.legacy_prs.subscribe();
            self.prs().notify_publication();
            receiver
        });
        let mut snapshots = self.snapshots.subscribe();
        let durable_changes = self.durable_changes.clone();
        let progress = self.progress.clone();
        let (mut initial_progress, mut progress_rx) = if options.progress {
            let (snapshot, receiver) = progress.subscribe();
            (Some(snapshot), Some(receiver))
        } else {
            (None, None)
        };
        let stopped = self.stopped.clone();
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut previous_prs: Option<Arc<String>> = None;
            let mut seen = None;
            let mut status = Vec::new();
            let mut revision = 0u64;
            let mut phone_closed = false;
            loop {
                let event = {
                    let event = snapshots.borrow_and_update();
                    let same_workers = seen.as_ref().is_some_and(|previous: &WatchTasksEvent| {
                        previous.workers == event.workers
                            && previous.queued_limit_labels == event.queued_limit_labels
                            && previous.queued_delegation_limit_labels
                                == event.queued_delegation_limit_labels
                            && previous.store_revision == event.store_revision
                    });
                    let mut readiness = event.subsystems.clone();
                    readiness.push(phone.borrow_and_update().clone());
                    if let Some(ranking) = &mut ranking {
                        readiness.push(ranking.borrow_and_update().clone());
                    }
                    let legacy_json = legacy.as_mut().and_then(|receiver| {
                        let next = receiver.borrow_and_update();
                        let next = next.as_ref()?;
                        if previous_prs
                            .as_ref()
                            .is_some_and(|previous| Arc::ptr_eq(previous, next))
                        {
                            return None;
                        }
                        previous_prs = Some(next.clone());
                        Some((**next).clone())
                    });
                    if !same_workers || status != readiness || legacy_json.is_some() {
                        revision = event.revision.max(revision + 1);
                        let snapshot = WatchTasksEvent {
                            revision,
                            workers: event.workers.clone(),
                            queued_limit_labels: event.queued_limit_labels.clone(),
                            queued_delegation_limit_labels: event
                                .queued_delegation_limit_labels
                                .clone(),
                            pr_watch_json: legacy_json,
                            store_path: event.store_path.clone(),
                            store_revision: event.store_revision,
                            subsystems: if status == readiness {
                                Vec::new()
                            } else {
                                status.clone_from(&readiness);
                                readiness
                            },
                            task_progress: initial_progress.take(),
                            task_presence: None,
                            archive_busy_task_ids: Vec::new(),
                            durable_changes: seen.as_ref().and_then(|previous| {
                                durable_changes.since(previous.store_revision, event.store_revision)
                            }),
                        };
                        seen = Some(WatchTasksEvent {
                            workers: snapshot.workers.clone(),
                            queued_limit_labels: snapshot.queued_limit_labels.clone(),
                            queued_delegation_limit_labels: snapshot
                                .queued_delegation_limit_labels
                                .clone(),
                            store_revision: snapshot.store_revision,
                            ..Default::default()
                        });
                        Some(snapshot)
                    } else {
                        None
                    }
                };
                if let Some(event) = event {
                    tokio::select! {
                        _ = stopped.cancelled() => break,
                        sent = tx.send(Ok(event)) => if sent.is_err() { break; },
                    }
                }
                loop {
                    tokio::select! {
                        _ = tx.closed() => return,
                        _ = stopped.cancelled() => return,
                        result = snapshots.changed() => {
                            if result.is_err() { return; }
                            break;
                        },
                        result = async { legacy.as_mut().expect("legacy subscription").changed().await }, if legacy.is_some() => {
                            if result.is_err() { legacy = None; }
                            break;
                        },
                        result = async { ranking.as_mut().expect("ranking subscription").changed().await }, if ranking.is_some() => {
                            if result.is_err() { ranking = None; }
                            break;
                        },
                        result = phone.changed(), if !phone_closed => {
                            phone_closed = result.is_err();
                            break;
                        },
                        result = async { progress_rx.as_mut().expect("progress subscription").recv().await }, if progress_rx.is_some() => {
                            use tokio::sync::broadcast::error::RecvError;
                            let update = match result {
                                Ok(update) => (*update).clone(),
                                Err(RecvError::Lagged(_)) => {
                                    let (snapshot, receiver) = progress.subscribe();
                                    progress_rx = Some(receiver);
                                    snapshot
                                }
                                Err(RecvError::Closed) => {
                                    progress_rx = None;
                                    continue;
                                }
                            };
                            let event = WatchTasksEvent {
                                task_progress: Some(update),
                                ..Default::default()
                            };
                            tokio::select! {
                                _ = stopped.cancelled() => return,
                                sent = tx.send(Ok(event)) => if sent.is_err() { return; },
                            }
                        }
                    }
                }
            }
        });
        tokio_stream::wrappers::ReceiverStream::new(rx)
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)]
    pub(super) fn submit_repo_worktree(
        &self,
        request: super::repo_feed::actions::WorktreeJob,
    ) -> Result<(), Status> {
        self.worktree_actions
            .try_send(request)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    Status::resource_exhausted("worktree action queue is full")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    Status::unavailable("Agent task store stopped")
                }
            })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn review_pr_head(&self, key: &gitterm_core::merge_plan::PrKey) -> Option<String> {
        let id = key.id();
        self.prs().read(|snapshot| {
            let pr = snapshot.watch.prs.get(&id).or_else(|| {
                snapshot
                    .groups
                    .values()
                    .flatten()
                    .flat_map(|group| &group.prs)
                    .find(|pr| pr.key == *key)
            })?;
            let head = &pr.snapshot.core.as_ref()?.head_ref;
            (!head.is_empty()).then(|| head.clone())
        })
    }

    pub async fn action(&self, request: HostActionRequest) -> Result<Value, String> {
        use super::protocol::v6::host_action_request::Action;
        match &request.action {
            Some(Action::SnapshotMaintenance(action)) => {
                #[cfg(target_os = "macos")]
                {
                    self.snapshot_maintenance(action).await?;
                    return Ok(Value::Null);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = action;
                    return Err("Snapshot maintenance requires the Mac owner".into());
                }
            }
            Some(Action::PrWatch(action)) => {
                let _admission = self.pr_commands.read().await;
                let command = serde_json::from_str(&action.command_json)
                    .map_err(|e| format!("Read PR watch command: {e}"))?;
                let prs = self.prs();
                return tokio::task::spawn_blocking(move || prs.command(command))
                    .await
                    .map_err(|e| format!("PR action worker: {e}"))?;
            }
            Some(Action::IndexOlderChats(_)) => {
                let _admission = self.pr_commands.read().await;
                let prs = self.prs();
                let local = self.local.upgrade().ok_or("Local chat host stopped")?;
                return tokio::task::spawn_blocking(move || {
                    let report = prs.index_older_chats(local.hosted_claude_sessions())?;
                    serde_json::to_value(report).map_err(|e| format!("Encode backfill result: {e}"))
                })
                .await
                .map_err(|e| format!("Index older chats worker: {e}"))?;
            }
            _ => {}
        }

        let conversation =
            if let Some(super::protocol::v6::host_action_request::Action::ResumeTaskWorker(
                action,
            )) = &request.action
            {
                let home = dirs::home_dir().ok_or("worker resume requires a home directory")?;
                let id = action.conversation_id.clone();
                tokio::task::spawn_blocking(move || {
                    let index = gitterm_core::find::shared_local_index(&home).refresh()?;
                    Ok::<_, String>(index.entries.iter().find(|entry| entry.id == id).map(
                        |entry| gitterm_core::task_commands::TaskConversationFact {
                            chat_id: entry.id.clone(),
                            cwd: entry.cwd.clone(),
                            remote: false,
                        },
                    ))
                })
                .await
                .map_err(|error| format!("Join task conversation lookup: {error}"))??
            } else {
                None
            };
        let (reply, result) = tokio::sync::oneshot::channel();
        self.actions
            .send(ActionRequest::Host(
                request,
                conversation.map(Box::new),
                reply,
            ))
            .map_err(|_| "task host stopped")?;
        result.await.map_err(|_| "task host stopped")?
    }

    #[cfg(target_os = "macos")]
    pub(super) async fn archive_old_workers(
        &self,
    ) -> Result<usize, super::task_panel::AutomaticArchiveError> {
        use super::task_panel::AutomaticArchiveError;

        let stopped = || AutomaticArchiveError::Other("task host stopped".into());
        let (reply, result) = tokio::sync::oneshot::channel();
        self.actions
            .send(ActionRequest::ArchiveOldWorkers(reply))
            .map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }

    #[cfg(target_os = "macos")]
    pub(super) fn seed_attention(&self, hub: &super::attention_service::AttentionHub) {
        let exec = self.executor.blocking_lock();
        if hub.needs_task_seed() {
            if let Some(store) = exec.host.store().as_ref() {
                hub.task_commits(store, [], [], true);
            }
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn hold_attention_executor(&self) -> impl Drop + '_ {
        self.executor.lock().await
    }

    #[cfg(all(test, unix))]
    pub(super) async fn update_test_task_store<T>(
        &self,
        update: impl FnOnce(&mut TaskStore) -> T,
    ) -> T {
        let mut executor = self.executor.lock().await;
        update(
            executor
                .host
                .store_mut()
                .as_mut()
                .expect("fixture task store"),
        )
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn queue_test_task(&self, task_id: &str) {
        let mut executor = self.executor.lock().await;
        executor
            .host
            .launch_queue_mut()
            .push(gitterm_core::task_host::QueuedTaskLaunch {
                limit_label: None,
                task_id: task_id.into(),
                preset_idx: None,
                origin: gitterm_core::task_commands::TaskLaunchOrigin::User,
                user_model_choice: false,
                worker_model_choice: false,
                caller_guard: None,
            });
        self.publish(&executor);
    }

    #[cfg(target_os = "macos")]
    #[allow(clippy::result_large_err)] // Preserve the RPC status at the blocking boundary.
    pub(super) fn set_attention_front(
        &self,
        hub: &super::attention_service::AttentionHub,
        key: super::attention_service::ViewerKey,
        request_id: String,
        front: super::attention_service::Front,
    ) -> Result<(), tonic::Status> {
        let Some(ack) = hub.set_front(key, request_id, front)? else {
            return Ok(());
        };
        let mut exec = self.executor.blocking_lock();
        let mut changed = false;
        hub.acknowledge_front(ack, |task| {
            if !self.owns_tasks() {
                return Err(tonic::Status::unavailable("Attention task owner stopped"));
            }
            let store =
                exec.host.store_mut().as_mut().ok_or_else(|| {
                    tonic::Status::unavailable("Attention task store unavailable")
                })?;
            changed = store
                .acknowledge_attention(task, &chrono::Utc::now().to_rfc3339())
                .map_err(|error| {
                    eprintln!("[attention] acknowledge task {task}: {error}");
                    tonic::Status::internal("could not acknowledge task attention")
                })?;
            Ok(())
        })?;
        if changed {
            self.publish(&exec);
        }
        Ok(())
    }

    pub(super) fn observe_chat_progress(
        &self,
        chat_id: &str,
        event: &gitterm_core::chat::types::HarnessEvent,
    ) {
        if !self.stopped.is_cancelled() {
            self.progress.chat(chat_id, event);
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn install_progress_feeds(&self, feeds: &Arc<super::repo_feed::checkout::Feeds>) {
        self.progress.install_feeds(feeds);
    }

    fn publish(&self, exec: &AgentExecutor) {
        let sessions = exec.workers.session_states();
        let working: HashSet<_> = sessions
            .iter()
            .filter(|state| state.task_live)
            .filter_map(|state| state.target.task_session_id.as_deref())
            .collect();
        let workers: Vec<_> = exec
            .host
            .store()
            .as_ref()
            .into_iter()
            .flat_map(|s| s.tasks())
            .flat_map(|task| {
                task.sessions.iter().map(|session| TaskWorkerRow {
                    task_id: task.task_id.clone(),
                    task_session_id: session.task_session_id.clone(),
                    workspace: task.workspace.name.clone(),
                    live: working.contains(session.task_session_id.as_str()),
                    needs_input: exec.workers.needs_input(&session.task_session_id),
                    agent_session_id: exec
                        .workers
                        .worker_id(&session.task_session_id)
                        .unwrap_or_default()
                        .into(),
                })
            })
            .collect();
        let queued_limit_labels = exec
            .host
            .launch_queue()
            .iter()
            .filter_map(|entry| {
                let label = entry.limit_label.clone()?;
                Some((entry.task_id.clone(), label))
            })
            .collect();
        let queued_delegation_limit_labels = exec.host.delegations().queued_limit_labels();
        let revision = exec.host.store().as_ref().map_or(0, TaskStore::revision);
        self.snapshots.send_if_modified(|snapshot| {
            let previous = &snapshot.workers;
            let prefix = previous
                .iter()
                .zip(&workers)
                .take_while(|(old, new)| old == new)
                .count();
            let workers_changed = prefix != previous.len() || prefix != workers.len();
            if !workers_changed
                && snapshot.store_revision == revision
                && snapshot.queued_limit_labels == queued_limit_labels
                && &snapshot.queued_delegation_limit_labels == queued_delegation_limit_labels
            {
                return false;
            }
            #[cfg(target_os = "macos")]
            if let Some(attention) = self.attention.as_ref().filter(|_| workers_changed) {
                let suffix = previous[prefix..]
                    .iter()
                    .rev()
                    .zip(workers[prefix..].iter().rev())
                    .take_while(|(old, new)| old == new)
                    .count();
                attention.update_worker_rows(
                    &previous[prefix..previous.len() - suffix],
                    &workers[prefix..workers.len() - suffix],
                );
            }
            snapshot.revision += 1;
            snapshot.workers = workers;
            snapshot.queued_limit_labels = queued_limit_labels;
            snapshot
                .queued_delegation_limit_labels
                .clone_from(queued_delegation_limit_labels);
            snapshot.store_revision = revision;
            true
        });
    }

    #[cfg(target_os = "macos")]
    pub(super) fn require_update_drain(&self) {
        self.update_drain.store(true, Ordering::Release);
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        let _transfer = self.transfer.lock().await;
        self.commands.close();
        self.stopped.cancel();
        if let Some(local) = self.local.upgrade() {
            local.install_tasks(None);
            local.install_task_events(None);
        }
        self.connection.lock().unwrap().take();
        let handles = std::mem::take(&mut *self.runtime.lock().unwrap());
        // Closed ingress drains the current operation; do not cancel blocking
        // preparation IO and release ownership while that IO is still writing.
        let mut runtime_errors = Vec::new();
        for handle in handles {
            if let Err(error) = handle
                .await
                .map_err(|e| format!("join task host runtime: {e}"))
                .and_then(|result| result)
            {
                runtime_errors.push(error);
            }
        }
        if let Err(error) = self.stop_prs().await {
            runtime_errors.push(error);
        }
        #[cfg(target_os = "macos")]
        {
            let hold = self.pr_index_hold.lock().unwrap().take();
            if let Some(hold) = hold {
                if let Err(error) = tokio::task::spawn_blocking(move || hold.release())
                    .await
                    .map_err(|error| format!("Join chat index shutdown: {error}"))
                    .and_then(|result| result)
                {
                    runtime_errors.push(error);
                }
            }
        }
        let browser = self.browser.write().unwrap().take();
        if let Some(browser) = browser {
            if let Err(error) = browser.shutdown().await {
                // A browser can outlive this agent independently of its task leases.
                eprintln!("[agent] browser shutdown: {error}");
            }
        }
        if let Some(local) = self.local.upgrade() {
            local.install_browser(None);
        }
        let exec = self.executor.lock().await;
        exec.host.shutdown();
        exec.terminals.shutdown().await?;
        // Failure retains both marker and lock: never overlap a live worker.
        match std::fs::remove_file(&self.marker) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove clean task marker: {e}")),
        }
        self.lock.lock().unwrap().take();
        if runtime_errors.is_empty() {
            Ok(())
        } else {
            Err(runtime_errors.join("; "))
        }
    }
}

fn start_browser(
    executor: &Arc<tokio::sync::Mutex<AgentExecutor>>,
    callers: Arc<AgentCallerFacts>,
    local: Weak<LocalHost>,
    prepared: (
        gitterm_browser::browser_mcp::BrowserMcpConnection,
        gitterm_browser::browser_mcp::BrowserMcpServer,
    ),
    snapshots: watch::Sender<WatchTasksEvent>,
    ready: Arc<AtomicBool>,
) -> Result<super::browser_host::BrowserHost, String> {
    let descriptor = (
        prepared.0.endpoint().to_owned(),
        prepared.0.terminal_environment(None)[1].1.clone(),
    );
    if ready.load(Ordering::Acquire) {
        if let Some(local) = local.upgrade() {
            local.install_browser(Some(descriptor.clone()));
        }
    }
    super::browser_host::BrowserHost::start(
        Arc::downgrade(executor),
        callers,
        local.clone(),
        prepared,
        move |result| {
            ready.store(result.is_ok(), Ordering::Release);
            if let Some(local) = local.upgrade() {
                local.install_browser(result.as_ref().ok().map(|()| descriptor.clone()));
            }
            match result {
                Ok(()) => mcp_status(&snapshots, subsystem("browser_mcp", "", "")),
                Err(error) => {
                    mcp_status(&snapshots, subsystem("browser_mcp", "unavailable", &error))
                }
            }
        },
    )
}

#[cfg(not(target_os = "macos"))]
fn watch_legacy_workspaces(
    prs: gitterm_core::work::pr_watch::LivePrs,
    root: &Path,
) -> gitterm_core::work::pr_watch::LivePrs {
    use gitterm_core::workspace_config::WorkspacesFile;

    let path = root.join(gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE);
    prs.with_catalog_source(move || {
        let bytes = std::fs::read(&path)
            .map_err(|error| format!("Read workspaces {}: {error}", path.display()))?;
        let mut file: WorkspacesFile = serde_json::from_slice(&bytes)
            .map_err(|error| format!("Read workspaces {}: {error}", path.display()))?;
        file.normalize_repos();
        Ok(Arc::new(file))
    })
}

impl Drop for AgentTaskHost {
    fn drop(&mut self) {
        self.commands.close();
        self.stopped.cancel();
        if let Some(local) = self.local.upgrade() {
            local.install_tasks(None);
            local.install_browser(None);
            local.install_task_events(None);
        }
        // Dropping handles detaches the driver: close above makes it drain its
        // current operation and reap workers while retaining its lock clone.
        self.runtime.get_mut().unwrap().clear();
        // Unclean drop leaves the marker. Normal termination awaits shutdown.
    }
}

pub(super) fn refuse_live_launches(
    store: &TaskStore,
    permit_delegate_recovery: bool,
) -> Result<(), String> {
    use gitterm_core::tasks::DelegationChild;
    // A delegated session has a durable checkout fence during recovery.
    // Other saved launches have no such fence and must already be drained.
    let recovering: HashSet<_> = store
        .delegations()
        .iter()
        .filter_map(|delegation| match &delegation.child {
            DelegationChild::TaskSession {
                task_id,
                task_session_id: Some(session),
                ..
            } if permit_delegate_recovery
                && (delegation.status.is_active() || delegation.worker_recovery_required) =>
            {
                Some((task_id.as_str(), session.as_str()))
            }
            _ => None,
        })
        .collect();
    for task in store.tasks() {
        for session in &task.sessions {
            if recovering.contains(&(task.task_id.as_str(), session.task_session_id.as_str())) {
                continue;
            }
            // Startup recovery fences inspection failures on the affected
            // checkout. Confirmed live legacy launches still bar cutover.
            if session.launch_identity.as_ref().is_some_and(|identity| {
                gitterm_core::worker_process::recorded_launch_is_live(identity) == Ok(true)
            }) {
                return Err(format!(
                    "task ownership refused: live launch in task {}, session {}",
                    task.task_id, session.task_session_id
                ));
            }
        }
    }
    Ok(())
}

pub(super) struct AgentDeliverySink(pub(super) Weak<LocalHost>);
fn status(result: super::protocol::v6::DeliveryResult) -> DeliveryStatus {
    match result.status.as_str() {
        "delivered" => DeliveryStatus::Delivered,
        "failed" => DeliveryStatus::Failed {
            detail: result.detail,
        },
        _ => DeliveryStatus::Held,
    }
}

impl AgentDeliverySink {
    fn chat_state_with(
        &self,
        uid: &str,
        admission: DeliveryAdmission,
    ) -> Result<Option<DeliveryChatState>, String> {
        let Some(local) = self.0.upgrade() else {
            return Ok(None);
        };
        if let Some((_, activity, _)) = local.delivery_target(uid) {
            return Ok(activity.map(|activity| DeliveryChatState {
                busy: !admission.allows(activity),
            }));
        }
        Ok(None)
    }
    fn deliver_with(
        &self,
        request: DeliveryRequest,
        admission: DeliveryAdmission,
    ) -> ExecFuture<'_, DeliveryStatus> {
        Box::pin(async move {
            if uuid::Uuid::parse_str(&request.id).is_err()
                || !session::valid_task_host_uid(&request.session_uid)
                || request.prompt.is_empty()
            {
                return Err("delivery requires UUID id, valid pane session_uid and prompt".into());
            }
            let Some(local) = self.0.upgrade() else {
                return Ok(DeliveryStatus::Held);
            };
            local.validate_delivery(&request)?;
            if let Some(receipt) = self.receipt(&request.id)? {
                return Ok(receipt);
            }
            if let Some((_, activity, _)) = local.delivery_target(&request.session_uid) {
                if activity.is_none() {
                    return Ok(DeliveryStatus::Held);
                }
                local
                    .start_delivery(
                        super::protocol::v6::TaskHostDeliver {
                            id: request.id.clone(),
                            session_uid: request.session_uid,
                            prompt: request.prompt,
                        },
                        admission,
                    )
                    .map_err(|e| format!("deliver to agent chat: {}", e.message()))?;
            }
            Ok(local
                .delivery_receipt(&request.id)
                .map(status)
                .unwrap_or(DeliveryStatus::Held))
        })
    }
}

impl DeliverySink for AgentDeliverySink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        self.chat_state_with(uid, DeliveryAdmission::IdleOnly)
    }

    fn receipt(&self, id: &str) -> Result<Option<DeliveryStatus>, String> {
        Ok(self
            .0
            .upgrade()
            .and_then(|l| l.delivery_receipt(id))
            .filter(|r| r.status != "held")
            .map(status))
    }

    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        self.deliver_with(request, DeliveryAdmission::IdleOnly)
    }
}

pub(super) struct WorkerResultSink(pub(super) AgentDeliverySink);

impl DeliverySink for WorkerResultSink {
    fn chat_state(&self, uid: &str) -> Result<Option<DeliveryChatState>, String> {
        self.0.chat_state_with(uid, DeliveryAdmission::DuringTurn)
    }

    fn receipt(&self, id: &str) -> Result<Option<DeliveryStatus>, String> {
        self.0.receipt(id)
    }

    fn deliver(&self, request: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        self.0.deliver_with(request, DeliveryAdmission::DuringTurn)
    }
}

pub struct AgentCallerFacts {
    local: Weak<LocalHost>,
}
impl AgentCallerFacts {
    pub(super) fn new(local: Weak<LocalHost>) -> Self {
        Self { local }
    }
}
#[cfg(target_os = "macos")]
impl AgentCallerFacts {
    pub(super) fn chat_runtime_id(chat_id: &str, generation: Option<&str>) -> usize {
        generation.map_or_else(
            || identity_hash(chat_id),
            |generation| identity_hash((chat_id, generation)),
        ) as usize
    }

    pub(super) fn browser_catalog_callers(&self, uids: &HashSet<String>) -> Vec<Caller> {
        self.batch_chat_callers(Some(uids))
    }

    fn batch_chat_callers(&self, browser: Option<&HashSet<String>>) -> Vec<Caller> {
        let Some(local) = self.local.upgrade() else {
            return Vec::new();
        };
        let Ok(snapshot) = local.acp_catalog_snapshot() else {
            return Vec::new();
        };
        let Ok(rows) = &snapshot.phone_rows else {
            return Vec::new();
        };
        let chats = local.agent_chats();
        let catalog = chats
            .iter()
            .any(|chat| chat.is_acp)
            .then(|| super::local_host::acp::catalog::Catalog::new(&snapshot).ok())
            .flatten();
        let calls = chats
            .into_iter()
            .filter_map(|chat| {
                if browser.is_some_and(|uids| !uids.contains(&chat.session_uid)) {
                    return None;
                }
                if chat.is_acp {
                    let (chat, generation) = local.live_acp_caller(&chat.session_uid).ok()??;
                    let workspace = local
                        .acp_caller_owner(catalog.as_ref()?, &chat, browser.is_some())
                        .ok()?;
                    Self::caller_from_chat(chat, Some(&generation), workspace).ok()
                } else {
                    let workspace = Self::legacy_workspace(&local, &chat, rows).ok()?;
                    Self::caller_from_chat(chat, None, workspace).ok()
                }
            })
            .collect();
        if local.acp_catalog_current(&snapshot) {
            calls
        } else {
            Vec::new()
        }
    }

    fn caller_from_chat(
        chat: super::claude_chats::ChatInfo,
        generation: Option<&str>,
        workspace: &gitterm_core::workspace_config::WorkspaceConfig<String>,
    ) -> Result<Caller, String> {
        let home = PathBuf::from(&workspace.dir);
        let repos: Vec<PathBuf> = workspace.repos.iter().map(PathBuf::from).collect();
        if !home.is_absolute()
            || repos.iter().any(|repo| !repo.is_absolute())
            || !Path::new(&chat.cwd).is_absolute()
        {
            return Err("caller workspace paths must be absolute".into());
        }
        Ok(Caller {
            target: session::Target {
                tab_id: Self::chat_runtime_id(&chat.chat_id, generation),
                session_uid: chat.session_uid.clone(),
                task_id: None,
                task_session_id: None,
            },
            workspace_uid: workspace.workspace_uid.as_ref().map_or_else(
                || identity_hash((&workspace.name, &home, &repos)),
                identity_hash,
            ),
            local_root: Some(home.clone()),
            tab: CallerTab {
                session_uid: chat.session_uid,
                chat_session_id: chat.claude_session_id,
                workspace: workspace.name.clone(),
                cwd: chat.cwd.into(),
                remote: false,
                home,
                repos,
            },
        })
    }

    fn legacy_workspace<'a>(
        local: &LocalHost,
        chat: &super::claude_chats::ChatInfo,
        rows: &'a [gitterm_core::workspace_config::WorkspaceConfig<String>],
    ) -> Result<&'a gitterm_core::workspace_config::WorkspaceConfig<String>, String> {
        let workspace_uid = local.phone_workspace_uid(&chat.chat_id);
        let mut matches = rows.iter().filter(|workspace| {
            workspace.active
                && workspace_uid.as_ref().map_or_else(
                    || workspace.name == chat.workspace,
                    |uid| workspace.workspace_uid.as_ref() == Some(uid),
                )
        });
        let workspace = matches
            .next()
            .ok_or("calling workspace is closed or unknown")?;
        if matches.next().is_some() {
            return Err("calling workspace identity is ambiguous".into());
        }
        Ok(workspace)
    }

    fn legacy_chat(local: &LocalHost, uid: &str) -> Result<(Caller, Option<String>), String> {
        let snapshot = local
            .workspace_catalog()
            .ok_or("workspace catalog unavailable")?
            .snapshot()
            .map_err(|error| format!("workspace catalog unavailable: {error:?}"))?;
        let chat = local
            .agent_chats()
            .into_iter()
            .find(|chat| !chat.is_acp && chat.session_uid == uid)
            .ok_or("The agent chat caller is closed or unknown")?;
        let rows = snapshot
            .phone_rows
            .as_ref()
            .map_err(|error| format!("{error:?}"))?;
        let workspace = Self::legacy_workspace(local, &chat, rows)?;
        let caller = Self::caller_from_chat(chat, None, workspace)?;
        Ok((caller, workspace.workspace_uid.clone()))
    }
}

#[cfg(target_os = "macos")]
fn identity_hash(value: impl std::hash::Hash) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}
impl CallerFacts for AgentCallerFacts {
    #[cfg(target_os = "macos")]
    fn task_caller_guard(&self, caller: Option<&str>) -> Result<Option<Caller>, String> {
        let Some(uid) = caller else { return Ok(None) };
        let local = self.local.upgrade().ok_or("agent shutting down")?;
        if local.live_acp_caller(uid)?.is_some() {
            return self.caller(uid).map(Some);
        }
        Ok(None)
    }

    #[cfg(target_os = "macos")]
    fn task_workspace_uid(
        &self,
        caller: Option<&str>,
        name: &str,
        repository: &Path,
    ) -> Result<Option<String>, String> {
        let Some(local) = self.local.upgrade() else {
            return Ok(None);
        };
        if let Some(uid) = caller {
            if let Some((_, _, workspace)) = local.authorize_acp_caller(uid, Some(repository))? {
                return workspace
                    .workspace_uid
                    .map(Some)
                    .ok_or("missing ACP workspace identity".into());
            }
        }
        let Some(snapshot) = local
            .workspace_catalog()
            .and_then(|writer| writer.snapshot().ok())
        else {
            return Ok(None);
        };
        let Ok(rows) = &snapshot.phone_rows else {
            return Ok(None);
        };
        let granted = |row: &&gitterm_core::workspace_config::WorkspaceConfig<String>| {
            super::server::GitTermAgentService::checkout_grants(row).contains(repository)
        };
        if let Some(caller) = caller {
            if let Some(chat) = local
                .agent_chats()
                .into_iter()
                .find(|chat| !chat.is_acp && chat.session_uid == caller)
            {
                if let Some(uid) = local.phone_workspace_uid(&chat.chat_id) {
                    if rows
                        .iter()
                        .filter(granted)
                        .any(|row| row.workspace_uid.as_ref() == Some(&uid))
                    {
                        return Ok(Some(uid));
                    }
                }
            }
        }
        let mut matches = rows.iter().filter(|row| row.name == name).filter(granted);
        let uid = matches.next().and_then(|row| row.workspace_uid.clone());
        Ok(uid.filter(|_| matches.next().is_none()))
    }

    #[cfg(target_os = "macos")]
    fn workspace_document(
        &self,
    ) -> Option<Result<Arc<gitterm_core::workspace_config::WorkspacesFile>, String>> {
        let local = self.local.upgrade()?;
        let writer = local.workspace_catalog()?;
        Some(
            writer
                .snapshot()
                .and_then(|snapshot| snapshot.task_workspaces.clone())
                .map_err(|error| format!("workspace catalog unavailable: {error:?}")),
        )
    }

    fn caller(&self, _uid: &str) -> Result<Caller, String> {
        #[cfg(target_os = "macos")]
        {
            let local = self.local.upgrade().ok_or("agent shutting down")?;
            if let Some((chat, generation)) = local.live_acp_caller(_uid)? {
                let snapshot = local
                    .workspace_catalog()
                    .ok_or("workspace catalog unavailable")?
                    .snapshot()
                    .map_err(|error| format!("workspace catalog unavailable: {error:?}"))?;
                let catalog = super::local_host::acp::catalog::Catalog::new(&snapshot)?;
                let workspace = local.acp_caller_owner(&catalog, &chat, false)?;
                return Self::caller_from_chat(chat, Some(&generation), workspace);
            }
            Self::legacy_chat(&local, _uid).map(|(caller, _)| caller)
        }
        #[cfg(not(target_os = "macos"))]
        Err("workspace catalog unavailable".into())
    }

    #[cfg(target_os = "macos")]
    fn authorize_caller<'a>(&'a self, uid: &'a str) -> ExecFuture<'a, Caller> {
        Box::pin(async move {
            self.authorize_task_caller(uid)
                .await
                .map(|(caller, _)| caller)
        })
    }

    #[cfg(target_os = "macos")]
    fn authorize_task_caller<'a>(
        &'a self,
        uid: &'a str,
    ) -> ExecFuture<'a, (Caller, Option<gitterm_core::task_mcp::TaskCallerAdmission>)> {
        let local = self.local.clone();
        let uid = uid.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let host = local.upgrade().ok_or("agent shutting down")?;
                match host.authorize_acp_caller(&uid, None)? {
                    Some((chat, generation, workspace)) => {
                        let caller = Self::caller_from_chat(chat, Some(&generation), &workspace)?;
                        let admission = gitterm_core::task_mcp::TaskCallerAdmission {
                            session_uid: uid,
                            runtime_generation: Some(generation),
                            workspace_uid: workspace
                                .workspace_uid
                                .ok_or("missing ACP workspace identity")?,
                        };
                        Ok((caller, Some(admission)))
                    }
                    None => {
                        let (caller, workspace_uid) = Self::legacy_chat(&host, &uid)?;
                        let admission = workspace_uid.map(|workspace_uid| {
                            gitterm_core::task_mcp::TaskCallerAdmission {
                                session_uid: uid,
                                runtime_generation: None,
                                workspace_uid,
                            }
                        });
                        Ok((caller, admission))
                    }
                }
            })
            .await
            .map_err(|error| format!("check agent caller: {error}"))?
        })
    }

    #[cfg(target_os = "macos")]
    fn authorize_transport<'a>(&'a self, uid: &'a str) -> ExecFuture<'a, ()> {
        let local = self.local.clone();
        let uid = uid.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                local
                    .upgrade()
                    .ok_or("agent shutting down")?
                    .authorize_acp_transport(&uid)
            })
            .await
            .map_err(|error| format!("check ACP transport: {error}"))?
        })
    }

    fn chat_sessions(&self) -> Vec<session::State> {
        self.open_chat_callers()
            .into_iter()
            .map(|c| session::State {
                target: c.target,
                control: session::TurnControl::Harness,
                task_live: false,
                last_tab: false,
            })
            .collect()
    }

    fn task_chat_sessions(&self, _task: &str) -> Vec<session::State> {
        // Hosted chat runtimes have no task target. The progress inbox maps
        // saved task tabs separately, on catalog publications.
        Vec::new()
    }

    fn open_chat_callers(&self) -> Vec<Caller> {
        #[cfg(target_os = "macos")]
        return self.batch_chat_callers(None);
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }
}

fn live_workers(states: impl Iterator<Item = Result<WorkerState, String>>) -> u64 {
    // Unknown lifecycle is not proof that a worker is safe to interrupt.
    states
        .filter(|state| !matches!(state, Ok(WorkerState::Exited { .. })))
        .count() as u64
}

fn activity_count<'a>(
    workers: impl Iterator<Item = Result<WorkerState, String>>,
    runs: usize,
    delegations: impl Iterator<Item = &'a gitterm_core::tasks::DelegationStatus>,
) -> u64 {
    live_workers(workers)
        + runs as u64
        // A blocked or interrupted delegation is only a record; if its worker
        // still runs, `workers` has counted it.
        + delegations.filter(|status| status.is_active()).count() as u64
}

#[cfg(all(test, not(target_os = "macos")))]
#[test]
fn legacy_pr_watch_reads_current_workspaces_for_workers_and_older_chats() {
    use gitterm_core::work::pr_watch::LivePrs;

    let root = tempfile::tempdir().unwrap();
    let watch = watch_legacy_workspaces(
        LivePrs::new(
            root.path().into(),
            gitterm_core::tasks::TaskStore::path_for_config_root(root.path()),
            Arc::new(ServiceContext::production(root.path(), "legacy-pr-test").unwrap()),
            Some(root.path().into()),
            Arc::new(|| Err("PR client not supplied by test".into())),
        ),
        root.path(),
    );
    let path = root
        .path()
        .join(gitterm_core::workspace_document::LEGACY_WORKSPACES_FILE);
    assert!(watch
        .poll_worker_jobs()
        .unwrap_err()
        .contains("workspaces.json"));
    std::fs::write(path, r#"{"active_workspace":0,"workspaces":[]}"#).unwrap();
    watch.poll_worker_jobs().unwrap();
    assert_eq!(watch.index_older_chats(HashSet::new()).unwrap().scanned, 0);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // The data move and shutdown both stop the PR owner. This runtime is
    // single-threaded, so the owner has not registered yet when asked to stop.
    #[tokio::test]
    async fn stopping_prs_before_they_register_is_clean() {
        let desktop = tempfile::tempdir().unwrap();
        let lease = tempfile::tempdir().unwrap();
        let chats = super::super::claude_chats::ClaudeChatRegistry::new(Default::default());
        let local = LocalHost::new(&chats, lease.path(), "fixture".into()).unwrap();
        let owner = AgentTaskHost::start(
            desktop.path(),
            lease.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap();
        owner.stop_prs().await.unwrap();
        owner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stage6_work_root_is_explicit_in_agent() {
        use gitterm_browser::browser_engine::BrowserEngineKind;
        use gitterm_core::{
            chat_facts,
            plan_limits::{PlanLimitsFile, Provider, RoutingPin},
        };

        let desktop = tempfile::tempdir().unwrap();
        let lease = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let browser = tempfile::tempdir().unwrap();
        let chats = super::super::claude_chats::ClaudeChatRegistry::new(Default::default());
        let local = LocalHost::new(&chats, lease.path(), "fixture".into()).unwrap();
        let invalid_browser = desktop.path().join("browser.json");
        std::fs::write(&invalid_browser, b"invalid").unwrap();
        std::fs::write(
            browser.path().join("browser.json"),
            br#"{"engine":"gitterm"}"#,
        )
        .unwrap();
        let initial_pin = RoutingPin {
            provider: Provider::Claude,
            until: chrono::Utc::now().timestamp() + 3_600,
        };
        let limits_path = PlanLimitsFile::path_in(work.path());
        PlanLimitsFile {
            pin: Some(initial_pin.clone()),
            ..Default::default()
        }
        .save(&limits_path)
        .unwrap();
        let owner = AgentTaskHost::start_with_roots(
            desktop.path(),
            lease.path(),
            (work.path(), browser.path()),
            Arc::new(SessionManager::default()),
            &local,
            None,
            None,
        )
        .unwrap();

        {
            let mut executor = owner.executor.lock().await;
            assert_eq!(
                executor.workers.plan_limits.file().pin,
                Some(initial_pin.clone())
            );
            let pin = RoutingPin {
                provider: Provider::Codex,
                ..initial_pin
            };
            executor
                .set_worker_routing_pin(Some(pin.clone()))
                .await
                .unwrap();
            assert_eq!(PlanLimitsFile::load(&limits_path).pin, Some(pin));
        }
        assert_eq!(
            owner.task_store_path(),
            lease.path().canonicalize().unwrap().join("tasks.json")
        );
        assert_eq!(owner.recordings_dir(), browser.path().join("recordings"));
        assert_eq!(
            owner.browser_connection().unwrap().engine().kind(),
            Some(BrowserEngineKind::Gitterm)
        );
        assert_eq!(
            owner
                .browser_connection()
                .unwrap()
                .browser()
                .profile_dir()
                .await,
            browser.path().join("browser-profile")
        );

        owner
            .prs()
            .note_live_prs(
                "fixture",
                &[gitterm_core::merge_plan::PrRef {
                    repo: "owner/repo".into(),
                    number: 53,
                    url: "https://github.com/owner/repo/pull/53".into(),
                    extra: Default::default(),
                }],
            )
            .unwrap();
        let path = chat_facts::facts_path(
            &chat_facts::facts_dir(work.path()),
            gitterm_core::chats::ChatBackend::Claude,
            "fixture",
        )
        .unwrap();
        let facts = chat_facts::load_facts(&path).unwrap().unwrap();
        assert_eq!(facts.prs[0].key().id(), "owner/repo#53");

        let watch_path = gitterm_core::prs::WatchFile::path_in(work.path());
        let mut watch = gitterm_core::prs::WatchFile::default();
        let pr = gitterm_core::prs::WatchedPr::new(facts.prs[0].key());
        watch.prs.insert(pr.key.id(), pr);
        watch.save(&watch_path).unwrap();
        owner.prs().mark_told(&[]).unwrap();
        assert!(gitterm_core::prs::WatchFile::load(&watch_path)
            .prs
            .contains_key("owner/repo#53"));

        owner.shutdown().await.unwrap();
        for name in [
            "chat-meta",
            "pr-watch.json",
            "plan-limits.json",
            "pr-deliveries.json",
            "browser-profile",
            "recordings",
        ] {
            assert!(!desktop.path().join(name).exists(), "{name}");
        }
    }

    #[test]
    fn worker_recovery_backs_off_per_row_and_can_take_one_early() {
        let root = tempfile::tempdir().unwrap();
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        let fixture: gitterm_core::tasks::TaskStoreDocument = serde_json::from_str(include_str!(
            "../../tests/fixtures/stage45/tasks/old.tasks.json"
        ))
        .unwrap();
        let mut row = fixture.tasks.into_iter().next().unwrap();
        let mut schedule = RecoverySchedule::default();
        let start = Instant::now();
        for (id, delay) in [
            ("old-fence", Duration::from_secs(32)),
            ("new-fence", Duration::ZERO),
        ] {
            row.task_id = id.into();
            row.sessions = vec![serde_json::from_value(serde_json::json!({
                "task_session_id":id,"label":"fixture",
                "created_at":"fixture","updated_at":"fixture","worker":{"guarded":true}
            }))
            .unwrap()];
            store.insert(row.clone()).unwrap();
            let target = store.worker_recovery_target_for_session(id, id).unwrap();
            schedule.retry(start, RecoveryCheck::new(target, true), delay);
        }
        assert!(schedule.take_due(start + Duration::from_secs(1)).is_empty());
        let mut due = schedule.take_due(start + Duration::from_secs(2));
        assert_eq!(due.len(), 1);
        assert_eq!(due.pop().unwrap().0.target.task_id, "new-fence");
        let target = store
            .worker_recovery_target_for_session("old-fence", "old-fence")
            .unwrap();
        let (check, delay) = schedule.take(&target).expect("take only the requested row");
        assert_eq!(delay, Duration::from_secs(60));
        schedule.retry(start, check, delay);
        assert!(schedule
            .take_due(start + Duration::from_secs(59))
            .is_empty());
        assert_eq!(schedule.take_due(start + Duration::from_secs(60)).len(), 1);
    }
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn restart_fences_orphaned_bash_with_missing_or_interrupted_receipts() {
        use gitterm_core::tasks::{
            TaskLifecycle, TaskWorktreeState, WorkerExitDisposition, WorkerExitReceipt,
            WorkerProcessTracking, WorkerRecoveryReason,
        };
        use gitterm_core::worker_process::{capture_identity, macos};
        use std::{os::unix::process::CommandExt, process::Stdio};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::time::timeout;

        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let receipts = agent.path().join("worker-exit-receipts");
        std::fs::create_dir(&receipts).unwrap();
        let mut fixture: gitterm_core::tasks::TaskStoreDocument = serde_json::from_str(
            include_str!("../../tests/fixtures/stage45/tasks/old.tasks.json"),
        )
        .unwrap();
        let mut seed = fixture.tasks.remove(0);
        seed.lifecycle = TaskLifecycle::Ready;
        seed.worktree.state = TaskWorktreeState::Ready;
        let mut store = TaskStore::load(root.path().join("tasks.json")).unwrap();
        let mut writers = Vec::new();
        for (id, guarded, publish_receipt) in [
            ("legacy-no-receipt", false, false),
            ("guarded-no-receipt", true, false),
            ("no-receipt-attest", true, false),
            ("interrupted-receipt", true, true),
        ] {
            let checkout = root.path().join(id);
            std::fs::create_dir(&checkout).unwrap();
            let mut launch = tokio::process::Command::new("/bin/bash");
            launch
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    r#"
                    exec 3<&0
                    ( exec /bin/bash --noprofile --norc -c '
                        while IFS= read -r line; do
                            printf "%s\n" "$line" >> writes
                            printf "wrote\n"
                        done
                    ' <&3 3<&- ) &
                    printf '%s\n' "$!"
                    "#,
                ])
                .current_dir(&checkout)
                .env_remove("GITTERM_V6_WORKER_ATTEMPT")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            unsafe {
                launch.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut launcher = launch.spawn().unwrap();
            let mut input = launcher.stdin.take().unwrap();
            let mut output = BufReader::new(launcher.stdout.take().unwrap()).lines();
            let deadline = Duration::from_secs(5);
            assert!(timeout(deadline, launcher.wait())
                .await
                .unwrap()
                .unwrap()
                .success());
            let pid = timeout(deadline, output.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .parse()
                .unwrap();
            input.write_all(b"before recovery\n").await.unwrap();
            assert_eq!(
                timeout(deadline, output.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .as_deref(),
                Some("wrote")
            );
            assert_eq!(macos::info(pid).unwrap().unwrap().ppid, 1);
            let writer = capture_identity(pid).unwrap();
            let expected = WorkerRecoveryReason::CheckoutInUse {
                pid,
                command: "bash".into(),
                birth: Some(writer.birth.parse().unwrap()),
            };

            // Represent the recorded guard before it can publish a receipt.
            let mut guard = std::process::Command::new("/bin/sleep");
            guard.arg("30");
            // SAFETY: setsid is async-signal-safe and runs before exec.
            unsafe {
                guard.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut guard = guard.spawn().unwrap();
            let leader = capture_identity(guard.id()).unwrap();
            guard.kill().unwrap();
            guard.wait().unwrap();
            let path = worker_recovery::receipt_path(&receipts, id);
            assert!(!path.exists());
            if publish_receipt {
                let receipt = WorkerExitReceipt {
                    session_id: id.into(),
                    leader: leader.clone(),
                    disposition: WorkerExitDisposition::Interrupted,
                    code: Some(137),
                    tracking_failed: false,
                    tracking: Some(WorkerProcessTracking {
                        marker: uuid::Uuid::new_v4().to_string(),
                        groups: Default::default(),
                    }),
                    groups: None,
                    checkout_busy: false,
                };
                std::fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
            }
            let mut row = seed.clone();
            row.task_id = id.into();
            row.worktree.path = Some(checkout);
            row.sessions.push(
                serde_json::from_value(serde_json::json!({
                    "task_session_id":id,"label":"isolated guard",
                    "created_at":"fixture","updated_at":"fixture","launch_identity":leader,
                    "worker":{"guarded":guarded,"tracks_groups":guarded}
                }))
                .unwrap(),
            );
            store.insert(row).unwrap();
            store
                .record_lifecycle_signal(id, TaskLifecycle::Running, None, "fixture")
                .unwrap();
            writers.push((id, expected, input, output));
        }
        let chats = super::super::claude_chats::ClaudeChatRegistry::new(Default::default());
        let local = LocalHost::new(&chats, agent.path(), "fixture".into()).unwrap();
        let owner = AgentTaskHost::start(
            root.path(),
            agent.path(),
            Arc::new(SessionManager::default()),
            &local,
        )
        .unwrap();
        let read = || TaskStore::load_read_only(agent.path().join("tasks.json")).unwrap();
        let state = read();
        let unfenced = writers
            .iter()
            .filter_map(|(id, expected, _, _)| {
                let task = state.get(id).unwrap();
                let reason = task
                    .worker_recovery_fences
                    .first()
                    .map(|fence| &fence.reason);
                (reason != Some(expected)).then_some((id, reason, expected))
            })
            .collect::<Vec<_>>();
        assert!(
            unfenced.is_empty(),
            "live bash writers must be fenced: {unfenced:?}"
        );
        // Keep writing across the first scheduled recovery retry.
        tokio::time::sleep(Duration::from_millis(2200)).await;
        let deadline = Duration::from_secs(5);
        for (id, expected, mut input, mut output) in writers {
            let state = read();
            let task = state.get(id).unwrap();
            let fence = &task.worker_recovery_fences[0];
            assert_eq!(&fence.reason, &expected);
            if id == "no-receipt-attest" {
                use super::super::protocol::v6::{
                    host_action_request::Action, ReleaseWorkerFolderAction,
                };
                let result = owner
                    .action(HostActionRequest {
                        action: Some(Action::ReleaseWorkerFolder(ReleaseWorkerFolderAction {
                            task_id: id.into(),
                            expected_worktree: task
                                .worktree
                                .path
                                .as_ref()
                                .unwrap()
                                .display()
                                .to_string(),
                            expected_task_updated_at: task.updated_at.clone(),
                            recovery_fence_json: serde_json::to_string(fence).unwrap(),
                            attested_safe: true,
                        })),
                    })
                    .await
                    .unwrap();
                assert_eq!(
                    result,
                    serde_json::json!({"changed":true,"disposition":"owner-attested"})
                );
                let state = read();
                let released = state.get(id).unwrap();
                assert!(released.worker_recovery_fences.is_empty());
                assert_eq!(released.worker_folder_releases[0].fence, *fence);
            }
            input.write_all(b"still writing\n").await.unwrap();
            assert_eq!(
                timeout(deadline, output.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .as_deref(),
                Some("wrote")
            );
            drop(input);
            assert!(timeout(deadline, output.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none());
        }
        timeout(Duration::from_secs(20), async {
            loop {
                let state = read();
                if [
                    "legacy-no-receipt",
                    "guarded-no-receipt",
                    "interrupted-receipt",
                ]
                .into_iter()
                .all(|id| {
                    let task = state.get(id).unwrap();
                    task.worker_recovery_fences.is_empty()
                        && task.lifecycle == TaskLifecycle::Interrupted
                        && task.last_error.as_deref()
                            == Some("Agent restarted while this worker was active")
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("recovery released the checkouts after their writers exited");
        owner.shutdown().await.unwrap();
    }

    #[test]
    fn activity_counts_live_workers_runs_and_active_delegations() {
        use gitterm_core::tasks::DelegationStatus::*;
        let states = [
            Ok(WorkerState::Running),
            Ok(WorkerState::Exited { code: Some(0) }),
        ];
        let delegations = [
            Requested,
            Running,
            Blocked,
            Interrupted,
            Completed,
            Cancelled,
            Failed {
                message: "fixture".into(),
            },
        ];
        assert_eq!(activity_count(states.into_iter(), 1, delegations.iter()), 4);
        assert_eq!(
            activity_count(std::iter::empty(), 0, [Blocked, Interrupted].iter()),
            0
        );
        assert_eq!(
            activity_count(
                std::iter::once(Err("unknown lifecycle".into())),
                0,
                std::iter::empty()
            ),
            1
        );
    }

    #[tokio::test]
    async fn shutdown_reaps_owned_workers_before_unlocking() {
        check_shutdown_reaps_owned_workers(false, false).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn update_shutdown_reaps_owned_workers_before_unlocking() {
        check_shutdown_reaps_owned_workers(false, true).await;
    }

    #[tokio::test]
    async fn watcher_error_still_reaps_workers_and_removes_crash_marker() {
        check_shutdown_reaps_owned_workers(true, false).await;
    }

    async fn check_shutdown_reaps_owned_workers(watcher_error: bool, updating: bool) {
        let root = tempfile::tempdir().unwrap();
        let agent = tempfile::tempdir().unwrap();
        let chats = super::super::claude_chats::ClaudeChatRegistry::new(Default::default());
        let local = LocalHost::new(&chats, agent.path(), "fixture".into()).unwrap();
        #[cfg(target_os = "macos")]
        local.install_catalog_fixture(root.path(), agent.path());
        let sessions = Arc::new(SessionManager::default());
        let owner =
            AgentTaskHost::start(root.path(), agent.path(), sessions.clone(), &local).unwrap();
        let id = {
            let exec = owner.executor.lock().await;
            exec.terminals
                .spawn(
                    gitterm_core::task_host::command::TerminalCommand {
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), "exec sleep 60".into()],
                        env: [("PATH".into(), "/usr/bin:/bin".into())].into(),
                        cwd: root.path().canonicalize().unwrap(),
                    },
                    "worker-session".into(),
                )
                .await
                .unwrap()
        };
        assert_eq!(owner.task_activity().await, 1);
        assert!(owner.has_active_work().await);
        let identity = owner
            .executor
            .lock()
            .await
            .terminals
            .child_identity(&id)
            .unwrap()
            .unwrap();
        #[cfg(target_os = "macos")]
        if updating {
            owner.require_update_drain();
        }
        #[cfg(not(target_os = "macos"))]
        let _ = updating;
        if watcher_error {
            owner.runtime.lock().unwrap().push(tokio::spawn(async {
                Err("fixture watcher teardown timeout".to_owned())
            }));
            assert!(owner
                .shutdown()
                .await
                .unwrap_err()
                .contains("fixture watcher teardown timeout"));
        } else {
            #[cfg(target_os = "macos")]
            if updating {
                use super::super::update::driver::Drain;
                let activity = &sessions.activity;
                assert!(!activity.close_for_update(false));
                assert!(activity.close_for_update(true));
                let shutdown = owner.clone();
                let receipt = tempfile::tempdir().unwrap();
                Drain::fixture(receipt.path(), Duration::from_secs(25))
                    .shutdown(async move { shutdown.shutdown().await.map_err(Into::into) })
                    .await
                    .expect("real worker drain missed the deadline");
            } else {
                owner.shutdown().await.unwrap();
            }
            #[cfg(not(target_os = "macos"))]
            owner.shutdown().await.unwrap();
        }
        assert!(
            !owner.marker.exists(),
            "watcher error must not skip clean shutdown"
        );
        assert_eq!(owner.task_activity().await, 0);
        assert!(!owner.has_active_work().await);
        assert!(matches!(
            owner.executor.lock().await.terminals.state(&id).unwrap(),
            WorkerState::Exited { .. }
        ));
        assert!(gitterm_core::worker_process::verify_identity(&identity).is_err());
        assert!(gitterm_core::state_lock::StateLock::try_acquire(
            root.path(),
            gitterm_core::state_lock::TASK_LOCK_FILE
        )
        .unwrap()
        .is_some());
    }
}

#[cfg(all(test, unix))]
#[path = "task_executor_tests.rs"]
mod runtime_tests;

#[cfg(test)]
#[path = "mcp_restart_tests.rs"]
mod mcp_restart_tests;
