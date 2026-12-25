//! Desktop projection of agent-owned tasks and workers.

use anyhow::{Context as _, Result};
use gitterm_core::{
    preview::{
        Preview,
        service::{ServiceContext, preview_notice},
    },
    session,
    task_commands::{TaskCreate, TaskMutationAction, TaskMutationFacts},
    task_host::{OpenSession, TaskHost},
    task_mcp::{CreateTaskRequest, TaskControlEnvelope, TaskControlReceiver, TaskControlSender},
    tasks::{StoppingBoundary, TaskStore},
};
use gpui::{App, AppContext, Context, Entity, Global, Subscription, Task};
use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

#[cfg(test)]
use std::time::SystemTime;

#[cfg(test)]
pub(crate) type TerminalSpecHook =
    Box<dyn Fn(&mut gitterm_core::task_host::command::TerminalCommand)>;

#[path = "task_host_agent.rs"]
mod agent;
#[path = "task_host_mirror.rs"]
mod mirror;
pub(crate) use mirror::{RECONNECT_AGENT, actions_offline};
#[path = "task_host_preview.rs"]
mod preview_child;

#[path = "task_host_delivery.rs"]
mod delivery;
#[path = "task_host_launch.rs"]
mod launch;
#[path = "task_host_panel.rs"]
mod panel;
#[path = "task_host_progress.rs"]
mod progress;

pub(crate) struct TaskNotice(pub(crate) String);
impl gpui::EventEmitter<TaskNotice> for TaskHostOwner {}
#[cfg(test)]
pub(crate) use delivery::delivery_chats as test_delivery_chats;
pub(crate) use launch::{TerminalLaunched, prepare_saved_codex};

#[cfg(test)]
const SEED_STAGING: &str = ".tasks.seed.json";
#[cfg(test)]
const RESEED_POLL: Duration = Duration::from_secs(2);
/// Bounds quit: the servers were cancelled already; this only lets their
/// graceful shutdown finish before the runtime is dropped.
const SERVER_DRAIN: Duration = Duration::from_millis(500);
// Keep GPUI wakers out of channels shared with Tokio. Foreground ingress is
// polled so sending or dropping a server-side handle cannot own a UI task.
const INGRESS_POLL_MIN: Duration = Duration::from_millis(10);
const INGRESS_POLL_MAX: Duration = Duration::from_millis(250);
const INGRESS_ACTIVITY_WINDOW: Duration = Duration::from_secs(1);
#[derive(Default)]
pub(crate) struct IngressPoll {
    next: Option<Duration>,
    last_activity: Option<std::time::Instant>,
}
impl IngressPoll {
    pub(crate) fn activity(&mut self) {
        self.next = Some(INGRESS_POLL_MIN);
        self.last_activity = Some(std::time::Instant::now());
    }

    /// Return the next delay, doubling after empty polls. Known agent work
    /// stays at the minimum; unknown browser ingress backs off while idle.
    pub(crate) fn empty_poll(&mut self, keep_fast: bool) -> Duration {
        let now = std::time::Instant::now();
        if keep_fast
            || self
                .last_activity
                .is_some_and(|activity| now.duration_since(activity) < INGRESS_ACTIVITY_WINDOW)
        {
            self.next = Some(INGRESS_POLL_MIN);
            return INGRESS_POLL_MIN;
        }
        let delay = self.next.unwrap_or(INGRESS_POLL_MIN);
        self.next = Some((delay * 2).min(INGRESS_POLL_MAX));
        delay
    }
}
const SHUT_DOWN: &str = "GitTerm's task host has shut down";
/// The app's task host, for B6 chat descriptors and B8 panes.
pub(crate) struct GpuiTaskHost(pub(crate) Entity<TaskHostOwner>);
impl Global for GpuiTaskHost {}

/// Session teardown must precede accepting another task write from this caller.
pub(crate) fn revoke_caller(caller: &str, cx: &gpui::App) {
    if let Some(host) = cx.try_global::<GpuiTaskHost>() {
        let host = host.0.read(cx);
        if host.agent_caller(caller, cx).is_none() {
            host.host.revoke_caller(caller);
        }
    }
}

/// Where commands come from. Production takes the process ingress; tests
/// pass their own channel, because the process receiver is take-once.
pub(crate) enum Ingress {
    Process,
    #[cfg(test)]
    Channel(TaskControlSender, TaskControlReceiver),
}

type ProcessStream = Pin<Box<dyn tokio_stream::Stream<Item = TaskControlEnvelope> + Send>>;
enum Commands {
    Process(ProcessStream),
    #[cfg_attr(not(test), allow(dead_code))]
    Channel(TaskControlReceiver),
}
impl Commands {
    async fn next(&mut self) -> Option<TaskControlEnvelope> {
        use tokio_stream::StreamExt as _;
        match self {
            Self::Process(stream) => stream.next().await,
            Self::Channel(receiver) => receiver.recv().await,
        }
    }
}
impl Ingress {
    fn open(self) -> (TaskControlSender, Commands) {
        match self {
            // The only caller of command_stream in the GPUI process.
            Self::Process => (
                gitterm_core::task_mcp::command_sender(),
                Commands::Process(Box::pin(gitterm_core::task_host::command_stream())),
            ),
            #[cfg(test)]
            Self::Channel(sender, receiver) => (sender, Commands::Channel(receiver)),
        }
    }
}

pub(crate) struct HostConfig {
    pub roots: Arc<Preview>,
    /// Settings and the source for the isolated Preview agent.
    pub iced_config: PathBuf,
    pub ingress: Ingress,
}
impl HostConfig {
    pub(crate) fn production(roots: Arc<Preview>) -> Result<Self> {
        Ok(Self {
            roots,
            iced_config: crate::workspace_config::iced_config_dir()?,
            ingress: Ingress::Process,
        })
    }
}

pub(crate) use gitterm_core::state_lock::StateLock as HostLock;

/// Iced's file identity for re-seeding: its mtime, `None` while missing.
#[cfg(test)]
type Stamp = Option<SystemTime>;
#[cfg(test)]
fn source_stamp(source: &Path) -> std::io::Result<Stamp> {
    match std::fs::metadata(source) {
        Ok(meta) => meta.modified().map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Copies Iced's store into `<preview root>/tasks.json` and loads it from
/// there. The source is only read; the copy replaces the last good snapshot
/// only after it validates.
#[cfg(test)]
pub(crate) fn seed_copy(roots: &Preview, source: &Path) -> Result<(TaskStore, Stamp)> {
    let target = roots.scoped(&TaskStore::path_for_config_root(roots.root()))?;
    let stamp =
        source_stamp(source).with_context(|| format!("stat Iced tasks {}", source.display()))?;
    let bytes = match std::fs::read(source) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("read Iced tasks {}", source.display()));
        }
    };
    match bytes {
        // No Iced store yet: the preview's copy is empty too.
        None => match std::fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("clear {}", target.display()));
            }
        },
        Some(bytes) => {
            let staged = roots.scoped(&roots.root().join(SEED_STAGING))?;
            let validated = gitterm_core::atomic_file::write_atomically(&staged, &bytes)
                .map_err(anyhow::Error::msg)
                .and_then(|()| TaskStore::load_read_only(&staged).map_err(anyhow::Error::from))
                .and_then(|_| {
                    std::fs::rename(&staged, &target)
                        .with_context(|| format!("install {}", target.display()))
                });
            if let Err(error) = validated {
                let _ = std::fs::remove_file(&staged);
                return Err(error.context(format!("seed from {}", source.display())));
            }
        }
    }
    let store = TaskStore::load(&target)?;
    Ok((store, stamp))
}

/// Assert that a fixture projection has no local execution state.
#[cfg(test)]
pub(crate) fn owns_in_flight_work(host: &TaskHost) -> bool {
    !host.launch_queue().is_empty()
        || host.delegations().busy()
        || host.delegations().held_tabs().next().is_some()
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reseed {
    Unchanged,
    Reseeded,
    Failed,
}

struct Servers {
    log: gitterm_core::log_server::ServerState,
    jobs: Vec<tokio::task::JoinHandle<()>>,
    runtime: tokio::runtime::Runtime,
}

/// One shell pane holding a task session, as Iced's `task_control_value`
/// lists a tab of the task (src/main.rs `task_control_value`). The shell
/// pushes every such pane in Iced's tab order ([`TaskHostOwner::set_panes`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskPane {
    pub task_id: String,
    pub session: OpenSession,
    /// Working folder supplied by the legacy task-host fixtures.
    #[cfg(test)]
    pub folder: Option<PathBuf>,
}

pub(crate) struct TaskHostOwner {
    host: TaskHost,
    mirror: Option<mirror::Mirror>,
    _mirror_poll: Option<Task<()>>,
    agent: agent::AgentHost,
    #[cfg(test)]
    _agent_link: Option<Task<()>>,
    _agent_lifecycle: Option<Task<()>>,
    /// The shell's panes holding task sessions, as last pushed.
    panes: Vec<TaskPane>,
    pub(crate) terminal_callers: Vec<gitterm_core::delegation_state::Caller>,
    #[cfg(test)]
    pub(crate) folder_labels: std::collections::HashMap<PathBuf, Option<String>>,
    roots: Arc<Preview>,
    workspace_catalog: Option<gitterm_core::desktop_store::DesktopStore>,
    /// Iced's config dir; never written.
    iced_config: PathBuf,
    /// Source of the seeded fixture projection.
    #[cfg(test)]
    source: PathBuf,
    #[cfg(test)]
    stamp: Stamp,
    #[cfg(test)]
    seeded_fixture: bool,
    /// The latest seed problem, shown until a seed succeeds.
    pub(crate) notice: Option<String>,
    pub(super) agent_task_failure: Option<String>,
    servers: Option<Servers>,
    /// Dropped after the servers and their runtime on quit.
    lock: Option<Arc<HostLock>>,
    reaped: Option<std::sync::mpsc::Receiver<Result<()>>>,
    reap_reply: Option<std::sync::mpsc::Sender<Result<()>>>,
    /// Launched terminals no pane has adopted yet, by task session.
    terminals: std::collections::HashMap<String, launch::HostTerminal>,
    /// Conversation ownership includes terminals already adopted by a pane.
    terminal_conversations:
        std::collections::HashMap<String, gpui::WeakEntity<gitterm_terminal::TerminalView>>,
    #[cfg(test)]
    pub(crate) terminal_spec_hook: Option<TerminalSpecHook>,
    progress: std::collections::HashMap<String, progress::Pending>,
    _pump: Task<()>,
    #[cfg(test)]
    _reseed: Option<Task<()>>,
    _quit: Subscription,
}

impl TaskHostOwner {
    fn workspace_document(
        &self,
    ) -> Result<Arc<gitterm_core::workspace_config::WorkspacesFile>, String> {
        if let Some(store) = self
            .workspace_catalog
            .as_ref()
            .filter(|store| store.uses_agent_catalog())
        {
            return store.latest_catalog();
        }
        #[cfg(test)]
        {
            let mut file = match crate::workspace_config::read_iced_document(self.process_root()) {
                Ok(file) => file,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
                {
                    Default::default()
                }
                Err(error) => return Err(error.to_string()),
            };
            file.normalize_repos();
            Ok(Arc::new(file))
        }
        #[cfg(not(test))]
        Err("The owning agent's workspace catalog is unavailable".into())
    }

    /// Lock, seed, bind, then create the entity. Startup errors fail closed.
    #[cfg(test)]
    pub(crate) fn start(config: HostConfig, cx: &mut App) -> Result<Entity<Self>> {
        Self::start_with(
            config,
            None,
            None,
            mirror::Startup {
                ephemeral: true,
                seeded_fixture: true,
                ..Default::default()
            },
            cx,
        )
    }

    pub(crate) fn start_locked(
        config: HostConfig,
        lock: Arc<HostLock>,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let startup = mirror::Startup {
            ephemeral: true,
            decision: mirror::Decision::ReadOnly("Starting the Preview task agent".into()),
            ..Default::default()
        };
        let roots = config.roots.clone();
        let source = config.iced_config.clone();
        let owner = Self::start_with(config, Some(lock), None, startup, cx)?;
        if crate::safe_mode::active(cx) {
            owner.update(cx, |owner, cx| {
                owner.raise("Preview tasks are disabled in Safe Mode".into(), cx)
            });
            return Ok(owner);
        }
        let (supervisor, shutdown) = std::sync::mpsc::sync_channel(1);
        cx.global::<crate::lifetime::Barrier>()
            .register("preview-task-agent", move || match shutdown.recv() {
                Ok(child) => preview_child::Child::finish(child),
                Err(_) => Ok(()),
            });
        // Start on the background executor before quit can wait on the barrier.
        let start = cx.background_executor().spawn(async move {
            let (child, link) = preview_child::start(&roots, &source)?;
            supervisor
                .send(child)
                .map_err(|_| anyhow::anyhow!("Preview is closing"))?;
            Ok::<_, anyhow::Error>(link)
        });
        owner.update(cx, |_, cx| {
            cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let started = start.await;
                _ = owner.update(cx, |owner, cx| match started {
                    Ok(link) if !owner.is_shut_down() => {
                        owner.mirror = mirror::Decision::Mirror(Arc::new(link)).into_mirror();
                        owner._mirror_poll = owner.start_mirror_poll(None, cx);
                    }
                    Err(error) if !owner.is_shut_down() => {
                        owner.raise(format!("Preview tasks: {error:#}"), cx)
                    }
                    _ => {}
                });
            })
            .detach();
        });
        Ok(owner)
    }

    pub(crate) fn start_live(
        config: HostConfig,
        lock: Arc<HostLock>,
        services: Arc<ServiceContext>,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let startup = mirror::Startup {
            decision: mirror::Decision::Mirror(Arc::new(crate::local_agent::SystemLink)),
            ..Default::default()
        };
        Self::start_with(config, Some(lock), Some(services), startup, cx)
    }

    #[cfg(test)]
    pub(crate) fn start_fixture_agent_link(
        &mut self,
        agent: gitterm_core::remote::config::RemoteAgentConfig,
        cx: &mut Context<Self>,
    ) {
        self._agent_link =
            self.start_agent_link(Arc::new(crate::local_agent::FixtureLink(agent)), cx);
    }

    /// Start live services in tests while keeping each local listener on an
    /// OS-assigned port. Production startup continues to use the V6 bands.
    #[cfg(test)]
    pub(crate) fn start_live_for_test(
        config: HostConfig,
        lock: Arc<HostLock>,
        services: Arc<ServiceContext>,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        Self::start_with(
            config,
            Some(lock),
            Some(services),
            mirror::Startup {
                ephemeral: true,
                load_fixture_snapshot: true,
                ..Default::default()
            },
            cx,
        )
    }

    #[cfg(test)]
    pub(crate) fn start_agent_tasks_for_test(
        config: HostConfig,
        lock: Arc<HostLock>,
        services: Arc<ServiceContext>,
        link: Arc<dyn crate::local_agent::LocalAgentLink>,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let startup = mirror::Startup::fixture(link);
        Self::start_with(config, Some(lock), Some(services), startup, cx)
    }
    pub(super) fn is_live(&self) -> bool {
        !self.host.services().is_preview()
    }

    pub(super) fn process_root(&self) -> &Path {
        if self.is_live() {
            self.host.services().state_root()
        } else {
            self.roots.root()
        }
    }

    fn start_with(
        config: HostConfig,
        lock: Option<Arc<HostLock>>,
        live_services: Option<Arc<ServiceContext>>,
        startup: mirror::Startup,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        #[cfg_attr(not(test), allow(unused_mut))]
        let mut decision = startup.decision;
        let agent_task_failure = startup.agent_task_failure;
        let ephemeral_listeners = startup.ephemeral;
        let HostConfig {
            roots,
            iced_config,
            ingress,
        } = config;
        let live = live_services.is_some();
        let workspace_catalog = cx
            .try_global::<crate::workspace_config::LiveWorkspaces>()
            .filter(|store| store.0.uses_agent_catalog())
            .map(|store| store.0.clone());
        #[cfg(test)]
        let iced_tasks = if live {
            live_services
                .as_ref()
                .unwrap()
                .state_root()
                .join("tasks.json")
        } else {
            TaskStore::path_for_config_root(&iced_config)
        };
        let (lock, services) = if let Some(services) = live_services {
            let lock = lock.context("Live task host requires the admitted desktop lease")?;
            anyhow::ensure!(
                lock.root() == services.state_root()
                    || (lock.root() == roots.root()
                        && workspace_catalog
                            .as_ref()
                            .is_some_and(|catalog| catalog.root() == services.state_root())),
                "Live task host needs a matching desktop root or an authorized catalog projection"
            );
            (lock, services)
        } else {
            roots.create_private_dir(roots.root())?;
            roots.scoped(&roots.root().join(gitterm_core::state_lock::LOCK_FILE))?;
            let lock = match lock {
                Some(lock) => {
                    anyhow::ensure!(
                        lock.root() == roots.root(),
                        "host lock root differs from preview root"
                    );
                    lock
                }
                None => Arc::new(HostLock::acquire(roots.root())?),
            };
            let services =
                ServiceContext::preview(roots.clone()).context("preview task services")?;
            (lock, Arc::new(services))
        };
        #[cfg(test)]
        let (store, stamp) = if startup.seeded_fixture {
            seed_copy(&roots, &iced_tasks)?
        } else if startup.load_fixture_snapshot {
            let store = if startup.connect_fixture {
                TaskStore::load_read_only(&iced_tasks)?
            } else {
                TaskStore::load(&iced_tasks)?
            };
            (store, source_stamp(&iced_tasks)?)
        } else {
            (TaskStore::empty_read_only(), None)
        };
        #[cfg(not(test))]
        let store = TaskStore::empty_read_only();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .context("create GPUI task host runtime")?;
        let (sender, commands) = ingress.open();
        #[cfg(not(test))]
        let mirror_connection = None;
        #[cfg(test)]
        let mut mirror_connection = None;
        #[cfg(test)]
        if let mirror::Decision::Mirror(link) = &decision {
            let hello = mirror::hello();
            match link.connect_mirror(hello) {
                Ok(connection) => mirror_connection = Some(connection),
                Err(error) => {
                    decision = mirror::Decision::ReadOnly(format!("Tasks are read-only: {error}"))
                }
            }
        }
        let log = gitterm_core::log_server::ServerState::new();
        // Establish the log listener before publishing the host or starting MCP
        // dispatch. Production retains its existing V6 port selection.
        let log_job = runtime.spawn({
            let log = log.clone();
            let instance = services.task_mcp().instance_id().to_owned();
            async move {
                if live && !ephemeral_listeners {
                    gitterm_core::log_server::start_server(log, &instance).await;
                } else if let Err(error) =
                    gitterm_core::log_server::start_ephemeral_server(log).await
                {
                    eprintln!("preview log server: {error}");
                }
            }
        });
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if log
                        .bound_port
                        .lock()
                        .map_err(|error| {
                            eprintln!("Read GPUI log listener port: {error}");
                            anyhow::anyhow!("Read GPUI log listener port: {error}")
                        })?
                        .is_some()
                    {
                        return Ok(());
                    }
                    anyhow::ensure!(
                        !log_job.is_finished(),
                        "GPUI log listener failed before startup"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("bind GPUI log listener timed out")?
        })?;
        let jobs = vec![log_job];
        let (reap_reply, reaped) = std::sync::mpsc::channel();
        let barrier = cx.try_global::<crate::lifetime::Barrier>().cloned();
        let reaped = if let Some(barrier) = barrier {
            barrier.register("task-host-reaper", move || {
                reaped
                    .recv_timeout(crate::lifetime::DRAIN_TIMEOUT)
                    .context("shutdown phase task-host-reaper: timeout or worker stopped")?
            });
            None
        } else {
            Some(reaped)
        };
        #[cfg(test)]
        let host = if startup.connect_fixture {
            TaskHost::read_only(
                Some(store),
                (*services).clone(),
                sender,
                services.state_root(),
            )
        } else {
            TaskHost::new(
                Some(store),
                (*services).clone(),
                sender,
                services.state_root(),
                services.state_root(),
            )
        };
        #[cfg(not(test))]
        let host = TaskHost::read_only(
            Some(store),
            (*services).clone(),
            sender,
            services.state_root(),
        );
        Ok(cx.new(|cx| {
            let pump = cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                let mut commands = commands;
                while let Some(envelope) = commands.next().await {
                    if owner
                        .update(cx, |owner, cx| owner.mirror_control(envelope, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            #[cfg(test)]
            let reseed = (startup.seeded_fixture && !crate::safe_mode::active(cx)).then(|| {
                cx.spawn(async move |owner: gpui::WeakEntity<Self>, cx| {
                    loop {
                        cx.background_executor().timer(RESEED_POLL).await;
                        if owner
                            .update(cx, |owner, cx| {
                                owner.refresh_seed(cx);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            });
            // Synchronous: GPUI's quit timeout starts after the callbacks
            // return. Registered before the workspace owner's chat drain.
            let quit = cx.on_app_quit(|owner: &mut Self, cx| {
                owner.quit(cx);
                std::future::ready(())
            });
            let notice = agent_task_failure.clone().or_else(|| {
                #[cfg(test)]
                if startup.seeded_fixture
                    || startup.load_fixture_snapshot && !startup.connect_fixture
                {
                    return None;
                }
                decision.notice()
            });
            let mut owner = Self {
                host,
                mirror: decision.into_mirror(),
                _mirror_poll: None,
                agent: agent::AgentHost::default(),
                #[cfg(test)]
                _agent_link: None,
                _agent_lifecycle: None,
                panes: Vec::new(),
                terminal_callers: Vec::new(),
                #[cfg(test)]
                folder_labels: std::collections::HashMap::new(),
                roots,
                workspace_catalog,
                iced_config,
                #[cfg(test)]
                source: iced_tasks,
                #[cfg(test)]
                stamp,
                #[cfg(test)]
                seeded_fixture: startup.seeded_fixture,
                notice,
                agent_task_failure,
                servers: Some(Servers { log, jobs, runtime }),
                lock: Some(lock),
                reaped,
                reap_reply: Some(reap_reply),
                terminals: Default::default(),
                terminal_conversations: Default::default(),
                #[cfg(test)]
                terminal_spec_hook: None,
                progress: Default::default(),
                _pump: pump,
                #[cfg(test)]
                _reseed: reseed,
                _quit: quit,
            };
            if owner.is_live()
                && !cfg!(test)
                && !crate::safe_mode::active(cx)
                && std::env::var_os(crate::local_agent::AGENT_ROOT_ENV).is_none()
                && crate::local_agent::lifecycle::manages_root(
                    owner.host.services().state_root(),
                    dirs::home_dir().as_deref(),
                )
            {
                owner._agent_lifecycle = Some(crate::local_agent::lifecycle::start(cx));
            }
            owner._mirror_poll = owner.start_mirror_poll(mirror_connection, cx);
            owner
        }))
    }

    /// The task and browser servers for one native Claude chat, attributed
    /// to `caller` (the chat's `session_uid`); none once the servers have
    /// shut down.
    pub(crate) fn claude_mcp_servers(
        &self,
        caller: &str,
    ) -> Vec<gitterm_core::harness::claude::ClaudeMcpServer> {
        self.host.issue_caller(caller);
        self.claude_mcp_tools(caller)
    }

    /// Construct allowed tools without granting authority to an agent pane.
    pub(crate) fn claude_mcp_tools(
        &self,
        _caller: &str,
    ) -> Vec<gitterm_core::harness::claude::ClaudeMcpServer> {
        Vec::new()
    }

    /// The chrome uses exactly the MCP host's context, engine and runtime.
    pub(crate) fn browser_host(&self) -> Option<crate::browser::Host> {
        let servers = self.servers.as_ref()?;
        if let Some(mirror) = &self.mirror {
            return self.agent.linked().then(|| crate::browser::Host::Agent {
                link: mirror.link.clone(),
                generation: self.agent.generation,
                link_generation: mirror.link_generation.clone(),
                runtime: servers.runtime.handle().clone(),
                callers: self
                    .terminal_callers
                    .iter()
                    .filter(|c| !c.tab.remote)
                    .map(|c| c.target.session_uid.clone())
                    .collect(),
            });
        }
        None
    }

    pub(crate) fn host(&self) -> &TaskHost {
        &self.host
    }
    /// The shell supplies the pane labels from its catalog projection.
    pub(crate) fn set_panes(&mut self, panes: Vec<TaskPane>, _cx: &mut Context<Self>) {
        #[cfg(test)]
        crate::task_host_tests::label_legacy_fixture_panes(self, &panes, _cx);
        self.panes = panes;
    }
    /// Labels for tests with no owning agent catalog.
    #[cfg(test)]
    pub(crate) fn labelled_panes(&self) -> Vec<TaskPane> {
        self.panes
            .iter()
            .map(|pane| {
                let mut pane = pane.clone();
                if let Some(Some(label)) =
                    pane.folder.as_ref().and_then(|f| self.folder_labels.get(f))
                {
                    pane.session.label = label.clone();
                }
                pane
            })
            .collect()
    }
    pub(crate) fn panes(&self) -> &[TaskPane] {
        &self.panes
    }
    pub(crate) fn host_mut(&mut self) -> &mut TaskHost {
        &mut self.host
    }
    pub(crate) fn log_state(&self) -> Option<&gitterm_core::log_server::ServerState> {
        self.servers.as_ref().map(|servers| &servers.log)
    }
    #[cfg(test)]
    pub(crate) fn server_tasks(&self) -> Vec<tokio::task::AbortHandle> {
        self.servers
            .as_ref()
            .unwrap()
            .jobs
            .iter()
            .map(tokio::task::JoinHandle::abort_handle)
            .collect()
    }
    #[cfg(test)]
    pub(crate) fn log_port(&self) -> Option<u16> {
        let servers = self.servers.as_ref()?;
        *servers.log.bound_port.lock().unwrap()
    }
    #[cfg(test)]
    pub(crate) fn has_browser_listener(&self) -> bool {
        false
    }
    #[cfg(test)]
    pub(crate) fn refresh_seed(&mut self, cx: &mut Context<Self>) -> Reseed {
        let stamp = match source_stamp(&self.source) {
            Ok(stamp) => stamp,
            Err(error) => {
                self.raise(
                    format!("stat Iced tasks {}: {error}", self.source.display()),
                    cx,
                );
                return Reseed::Failed;
            }
        };
        if stamp == self.stamp {
            return Reseed::Unchanged;
        }
        let refreshed = if self.seeded_fixture {
            seed_copy(&self.roots, &self.source)
        } else {
            TaskStore::load_read_only(&self.source)
                .map(|store| (store, stamp))
                .map_err(anyhow::Error::from)
        };
        match refreshed {
            Ok((store, stamp)) => {
                self.host.replace_store(Some(store));
                self.stamp = stamp;
                if self.seeded_fixture {
                    self.notice = self.agent_task_failure.clone();
                }
                cx.notify();
                Reseed::Reseeded
            }
            Err(error) => {
                // Do not retry the same bad file every poll.
                self.stamp = stamp;
                self.raise(
                    format!("Task list refresh failed; keeping the last snapshot: {error:#}"),
                    cx,
                );
                Reseed::Failed
            }
        }
    }

    fn raise(&mut self, notice: String, cx: &mut Context<Self>) {
        eprintln!("{notice}");
        cx.emit(TaskNotice(notice.clone()));
        self.notice = Some(notice);
        cx.notify();
    }

    /// Close ingress and preserve existing run/terminal stop behavior. The
    /// reaper owns server, browser and child completion; the shell retains its
    /// lock through that completion and the later chat/job drains.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn shutdown(&mut self) {
        // Dropping each unadopted terminal kills its process group; GPUI
        // reaps the killed child when it releases the terminal.
        self.terminals.clear();
        self.stop(Vec::new());
    }

    /// [`Self::shutdown`] at quit, with the killed terminals' children
    /// reaped on the background thread too.
    pub(crate) fn quit(&mut self, cx: &mut App) {
        cx.set_global(crate::local_agent::Access(None));
        #[cfg(test)]
        {
            self._agent_link = None;
        }
        let terminals = self.stop_terminals(cx);
        self.stop(terminals);
    }

    fn stop(&mut self, terminals: Vec<gitterm_terminal::Backend>) {
        // Cancel UI receivers before normal server teardown can wake them.
        #[cfg(test)]
        {
            self._agent_link = None;
        }
        self._mirror_poll = None;
        for uid in self.agent.registrations.keys() {
            self.host.revoke_caller(uid);
        }
        self.agent = Default::default();
        self.host.shutdown();
        if let Some(Servers {
            log, jobs, runtime, ..
        }) = self.servers.take()
        {
            log.shutdown.notify_one();
            let lock = self.lock.take();
            let reply = self.reap_reply.take();
            let instance_dir = self.process_root().join(format!(
                "instance-{}",
                self.host.services().task_mcp().instance_id()
            ));
            let reap = move || {
                // Retain standalone host ownership until every shutdown phase
                // completes. Production also has the shell's outer lock guard.
                let retained_lock = lock;
                let result = (|| -> Result<()> {
                    runtime.block_on(async {
                        tokio::time::timeout(SERVER_DRAIN, async {
                            for job in jobs {
                                job.await.context("join preview server")?;
                            }
                            Ok::<_, anyhow::Error>(())
                        })
                        .await
                        .context("shutdown phase task-host-servers: timeout")?
                    })?;
                    let closing = terminals
                        .into_iter()
                        .filter_map(|mut terminal| terminal.close_for_shutdown())
                        .collect::<Vec<_>>();
                    let deadline = std::time::Instant::now() + SERVER_DRAIN;
                    for closed in closing {
                        closed
                            .recv_timeout(
                                deadline.saturating_duration_since(std::time::Instant::now()),
                            )
                            .context("close unpublished terminal before shutdown")?
                            .map_err(anyhow::Error::msg)?;
                    }
                    match std::fs::remove_dir_all(&instance_dir) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).with_context(|| {
                                format!("remove instance {}", instance_dir.display())
                            });
                        }
                    }
                    Ok(())
                })();
                if let Err(error) = &result {
                    eprintln!("{error:#}");
                }
                runtime.shutdown_timeout(Duration::ZERO);
                drop(retained_lock);
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            };
            if let Err(error) = std::thread::Builder::new()
                .name("gitterm-task-reaper".into())
                .spawn(reap)
            {
                eprintln!("shutdown phase task-host-reaper: could not start: {error}");
            }
        }
        if let Some(reaped) = self.reaped.take()
            && let Err(error) = reaped
                .recv_timeout(crate::lifetime::DRAIN_TIMEOUT)
                .context("shutdown phase task-host-reaper: timeout or worker stopped")
                .and_then(|result| result)
        {
            eprintln!("{error:#}");
        }
    }

    /// After stop admission is closed; completion may still be reaping.
    pub(crate) fn is_shut_down(&self) -> bool {
        self.servers.is_none()
    }
}

/// One GPUI chat pane, as the read arms see it.
#[derive(Clone, Debug)]
pub(crate) struct OpenChat {
    pub tab_id: usize,
    /// The task MCP caller: the pane's target `session_uid`.
    pub session_uid: String,
    /// The provider conversation id, once the first reply named it.
    pub conversation: Option<String>,
    pub task_id: Option<String>,
    pub task_session_id: Option<String>,
    pub cwd: PathBuf,
}

impl OpenChat {
    /// The pane as the reducer's session facts: every GPUI chat is a native
    /// harness chat, and the preview tracks no task live state.
    fn session_state(&self) -> session::State {
        session::State {
            target: session::Target {
                tab_id: self.tab_id,
                session_uid: self.session_uid.clone(),
                task_id: self.task_id.clone(),
                task_session_id: self.task_session_id.clone(),
            },
            control: session::TurnControl::Harness,
            task_live: false,
            last_tab: false,
        }
    }
}

/// The workspace owner's app-hosted chat panes; none before the window exists.
fn open_chats(cx: &App) -> Vec<OpenChat> {
    let Some(owner) = cx
        .try_global::<crate::work_sidebar::IcedWorkSource>()
        .and_then(|source| source.owner.upgrade())
    else {
        return Vec::new();
    };
    owner
        .read(cx)
        .chats
        .values()
        .filter(|pane| !pane.read(cx).is_agent_hosted())
        .map(|pane| {
            let pane = pane.read(cx);
            let target = pane.target();
            OpenChat {
                tab_id: target.tab_id,
                session_uid: target.session_uid,
                conversation: pane.chat_session_id(),
                task_id: target.task_id,
                task_session_id: target.task_session_id,
                cwd: pane.cwd().to_path_buf(),
            }
        })
        .collect()
}

/// Iced's `html_render` arm: a valid request from an open GPUI chat (every
/// GPUI chat is a native Claude chat).
#[cfg(test)]
#[path = "task_host_link_scale_tests.rs"]
mod link_scale_tests;
