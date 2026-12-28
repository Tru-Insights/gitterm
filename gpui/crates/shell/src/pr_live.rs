//! The Work projection and actions for the agent-owned PR watch.
#[path = "pr_stream.rs"]
mod pr_stream;

use crate::local_agent::LocalAgentLink;
use gitterm_core::{
    merge_plan::{MergePlan, PrKey},
    prs::WatchFile,
    work::{
        pr_actions::{LocalControl, PrActionConfirm},
        pr_live::Guard,
        pr_watch::{Command, PullRequestGroup},
    },
};
use gpui::{App, Global};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

#[derive(Default)]
pub(crate) struct SavedFactsChange {
    pub(crate) reset: bool,
    pub(crate) error: Option<String>,
    pub(crate) prs: HashSet<String>,
    pub(crate) plans: HashSet<String>,
    pub(crate) facts: HashSet<(gitterm_core::chats::ChatBackend, String)>,
}

impl SavedFactsChange {
    fn is_empty(&self) -> bool {
        !self.reset && self.prs.is_empty() && self.plans.is_empty() && self.facts.is_empty()
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub watch: WatchFile,
    pub plans: HashMap<String, MergePlan>,
    pub accounts: BTreeMap<String, String>,
    pub logins: BTreeMap<Option<String>, String>,
    pub groups: HashMap<String, Vec<PullRequestGroup>>,
    pub error: Option<String>,
    pub offline: bool,
}

#[derive(Clone)]
pub(crate) struct LivePrs {
    link: Result<Arc<dyn LocalAgentLink>, String>,
    commands: Option<tokio::sync::mpsc::UnboundedSender<Command>>,
    snapshot: Arc<Mutex<Snapshot>>,
    revision: Arc<AtomicU64>,
    facts_changes: tokio::sync::broadcast::Sender<Arc<SavedFactsChange>>,
}

impl Global for LivePrs {}

impl LivePrs {
    pub(crate) fn install(link: Option<Result<Arc<dyn LocalAgentLink>, String>>, cx: &mut App) {
        let link = link.unwrap_or_else(|| Err("Agent PR watch is unavailable".into()));
        let commands = link
            .as_ref()
            .ok()
            .map(|link| command_sender(link.clone(), cx.background_executor().clone()));
        let error = link
            .as_ref()
            .err()
            .cloned()
            .unwrap_or_else(|| "Waiting for agent PR watch".into());
        let live = Self {
            link,
            commands,
            snapshot: Arc::new(Mutex::new(Snapshot {
                error: Some(error),
                offline: true,
                ..Default::default()
            })),
            revision: Default::default(),
            facts_changes: tokio::sync::broadcast::channel(32).0,
        };
        if let Ok(link) = &live.link {
            pr_stream::start(live.clone(), link.clone(), cx);
        }
        cx.set_global(live);
    }

    #[cfg(test)]
    pub(crate) fn from_snapshot(snapshot: Snapshot) -> Self {
        Self {
            link: Err("Fixture has no PR watch stream".into()),
            commands: None,
            snapshot: Arc::new(Mutex::new(snapshot)),
            revision: Default::default(),
            facts_changes: tokio::sync::broadcast::channel(32).0,
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_commands(
        cx: &App,
        reply: serde_json::Value,
    ) -> (Self, std::sync::mpsc::Receiver<Command>) {
        let (send, received) = std::sync::mpsc::channel();
        let link: Arc<dyn LocalAgentLink> = Arc::new(FixturePrCommands { send, reply });
        let mut live = Self::from_snapshot(Snapshot::default());
        live.commands = Some(command_sender(
            link.clone(),
            cx.background_executor().clone(),
        ));
        live.link = Ok(link);
        (live, received)
    }

    pub(crate) fn read<R>(&self, read: impl FnOnce(&Snapshot) -> R) -> R {
        match crate::lock(&self.snapshot, "Read PR snapshot") {
            Ok(snapshot) => read(&snapshot),
            Err(error) => read(&Snapshot {
                error: Some(error),
                offline: true,
                ..Default::default()
            }),
        }
    }

    pub(crate) fn confirm(
        &self,
        guard: &Guard,
        confirm: &PrActionConfirm,
    ) -> Result<String, String> {
        self.forward(Command::Confirm {
            guard: Box::new(guard.clone()),
            confirm: confirm.clone(),
        })?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "Invalid PR confirmation response".into())
    }

    pub(crate) fn local_control(&self, control: LocalControl) -> Result<(), String> {
        self.forward(Command::Control(control)).map(|_| ())
    }

    pub(crate) fn review(
        &self,
        key: &PrKey,
        workspace_uid: Option<String>,
        branches: Option<gitterm_core::remote::protocol::v6::RepoCursor>,
    ) -> Result<Option<std::path::PathBuf>, String> {
        use gitterm_core::remote::client::{HostAction, PrWatchAction};
        use gitterm_core::remote::protocol::v6::PrReviewScope;
        if self.read(|snapshot| snapshot.offline) {
            return Err(crate::task_host::RECONNECT_AGENT.into());
        }
        let command_json = serde_json::to_string(&Command::Review(key.clone()))
            .map_err(|error| format!("Encode PR review: {error}"))?;
        let workspace_scoped = workspace_uid.is_some();
        let review_scope = workspace_uid.map(|workspace_uid| PrReviewScope {
            workspace_uid,
            branches,
        });
        let result = self
            .link
            .as_ref()
            .map_err(Clone::clone)?
            .host_action(HostAction::PrWatch(PrWatchAction {
                command_json,
                review_scope,
            }))?;
        if workspace_scoped {
            serde_json::from_value(result)
                .map_err(|error| format!("Read PR review checkout: {error}"))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn row_opened(&self, id: String, _now: Instant) {
        self.queue(Command::RowOpened(id));
    }

    pub(crate) fn window_focused(&self, _now: Instant) {
        self.queue(Command::WindowFocused);
    }

    pub(crate) fn request_worker_scan(&self, _cx: &App) {
        self.queue(Command::WorkerScan);
    }

    pub(crate) fn request_refresh(&self) {
        self.queue(Command::Refresh);
    }

    fn forward(&self, command: Command) -> Result<serde_json::Value, String> {
        if self.read(|snapshot| snapshot.offline) {
            return Err(crate::task_host::RECONNECT_AGENT.into());
        }
        mirror_command(self.link.as_ref().map_err(Clone::clone)?, command)
    }

    fn queue(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    pub(crate) fn link(&self) -> Result<Arc<dyn LocalAgentLink>, String> {
        self.link.clone()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn saved_facts_changes(
        &self,
    ) -> tokio::sync::broadcast::Receiver<Arc<SavedFactsChange>> {
        self.facts_changes.subscribe()
    }

    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn mirror_unavailable(&self, error: String) {
        if let Ok(mut snapshot) = self.snapshot.lock() {
            let changed = !snapshot.offline || snapshot.error.as_ref() != Some(&error);
            snapshot.offline = true;
            snapshot.error = Some(error.clone());
            if changed {
                let _ = self.facts_changes.send(Arc::new(SavedFactsChange {
                    error: Some(error),
                    ..Default::default()
                }));
            }
        }
    }
}

#[cfg(test)]
struct FixturePrCommands {
    send: std::sync::mpsc::Sender<Command>,
    reply: serde_json::Value,
}

#[cfg(test)]
impl LocalAgentLink for FixturePrCommands {
    fn connect(
        &self,
        _: crate::local_agent::Hello,
    ) -> Result<crate::local_agent::Connection, String> {
        Err("Fixture only supports PR commands".into())
    }

    fn host_action(
        &self,
        action: gitterm_core::remote::client::HostAction,
    ) -> Result<serde_json::Value, String> {
        let gitterm_core::remote::client::HostAction::PrWatch(action) = action else {
            return Err("Expected a PR command".into());
        };
        let command =
            serde_json::from_str(&action.command_json).map_err(|error| error.to_string())?;
        self.send.send(command).map_err(|error| error.to_string())?;
        Ok(self.reply.clone())
    }
}

#[cfg(test)]
use std::time::Duration;

fn mirror_command(
    link: &Arc<dyn crate::local_agent::LocalAgentLink>,
    command: gitterm_core::work::pr_watch::Command,
) -> Result<serde_json::Value, String> {
    use gitterm_core::remote::client::{HostAction, PrWatchAction};
    let command_json =
        serde_json::to_string(&command).map_err(|e| format!("Encode PR command: {e}"))?;
    link.host_action(HostAction::PrWatch(PrWatchAction {
        command_json,
        review_scope: None,
    }))
}
fn command_sender(
    link: Arc<dyn crate::local_agent::LocalAgentLink>,
    executor: gpui::BackgroundExecutor,
) -> tokio::sync::mpsc::UnboundedSender<gitterm_core::work::pr_watch::Command> {
    let (sender, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let requests = executor.clone();
    executor
        .spawn(async move {
            while let Some(command) = commands.recv().await {
                let link = link.clone();
                requests
                    .spawn(async move {
                        if let Err(error) = mirror_command(&link, command) {
                            eprintln!("[pr-watch] {error}");
                        }
                    })
                    .detach();
            }
        })
        .detach();
    sender
}

#[test]
fn slow_forwarded_pr_command_does_not_delay_unrelated_command() {
    struct Link {
        entered: std::sync::mpsc::Sender<()>,
        completed: std::sync::mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }
    impl crate::local_agent::LocalAgentLink for Link {
        fn connect(
            &self,
            _: crate::local_agent::Hello,
        ) -> Result<crate::local_agent::Connection, String> {
            Err("unused".into())
        }
        fn host_action(
            &self,
            action: gitterm_core::remote::client::HostAction,
        ) -> Result<serde_json::Value, String> {
            let gitterm_core::remote::client::HostAction::PrWatch(action) = action else {
                panic!("expected PR action");
            };
            if matches!(
                serde_json::from_str(&action.command_json).unwrap(),
                gitterm_core::work::pr_watch::Command::Wake
            ) {
                self.entered.send(()).unwrap();
                let (mutex, ready) = &*self.release;
                let _done = ready
                    .wait_while(mutex.lock().unwrap(), |done| !*done)
                    .unwrap();
            } else {
                self.completed.send(()).unwrap();
            }
            Ok(serde_json::json!({"ok":true}))
        }
    }
    let (entered, started) = std::sync::mpsc::channel();
    let (completed, finished) = std::sync::mpsc::channel();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let executor = gpui::BackgroundExecutor::new(Arc::new(gpui::ThreadedDispatcher::new()));
    let sender = command_sender(
        Arc::new(Link {
            entered,
            completed,
            release: release.clone(),
        }),
        executor,
    );
    sender
        .send(gitterm_core::work::pr_watch::Command::Wake)
        .unwrap();
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    sender
        .send(gitterm_core::work::pr_watch::Command::WindowFocused)
        .unwrap();
    let responsive = finished.recv_timeout(Duration::from_millis(500));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    responsive.expect("forwarding queue serialized unrelated commands");
}
