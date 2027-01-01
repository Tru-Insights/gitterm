//! Native chat composition. The shared workspace owner retains these entities;
//! docking/hiding never installs another runtime receiver.
mod acp;
pub(crate) use acp::OWNER_WORKSPACE_UID as ACP_OWNER_WORKSPACE_UID;
#[cfg(all(test, unix))]
pub(crate) mod agent_fixture;
#[cfg(test)]
mod auth;
mod background;
#[cfg(test)]
pub(crate) use acp::host_attention as acp_host_attention;
pub(crate) use acp::live_acp_catalog;
mod checkout;
mod controls;
#[cfg(test)]
mod fence;
#[cfg(test)]
mod lease;
#[cfg(test)]
mod managed;
mod navigation;
pub(crate) mod policy;
#[cfg(unix)]
pub(crate) mod preview_agent;
mod provider;
pub(crate) mod remote;
pub(crate) mod resume;
pub(crate) use navigation::{Navigation, navigation, worker_tab_target};
#[cfg(test)]
mod background_tests;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
pub(crate) mod queue_fixture;
#[cfg(test)]
mod remote_tests;
#[cfg(test)]
mod tests;
use anyhow::{Context as _, Result};
use gitterm_core::chat::{
    runtime::{DeliveryOutcome, RuntimeEvent},
    types::HarnessEvent,
};
use gitterm_core::{
    chat::{
        runtime::{CommandCorrelation, Session},
        state::{AgentEvent, RuntimeStamp},
    },
    session,
};
use gitterm_gpui_chat::{
    ChatIntent, ChatView,
    adapter::{Admission, AttemptId, ChatAdapter, Receipt, Update},
    events::{Entry, Record},
};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext, Context, Entity, EventEmitter, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Window, div,
};
#[cfg(test)]
use provider::Provider;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedChat {
    pub uid: String,
    pub cwd: PathBuf,
    pub provider: PathBuf,
    pub session_id: Option<String>,
    pub records: Vec<Record>,
}
impl SavedChat {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.uid.is_empty() && self.cwd.is_absolute() && self.provider.is_absolute(),
            "invalid preview chat metadata"
        );
        Ok(())
    }
}

struct Controller {
    adapter: ChatAdapter,
    target: session::Target,
    source: RuntimeStamp,
    runtime: Option<OwnedRuntime>,
    ready: bool,
    just_spawned: bool,
    live: bool,
    remote: bool,
    message: u64,
    chat_facts: gitterm_core::chat_facts::runtime::LiveFacts,
    correlations: HashMap<CommandCorrelation, AttemptId>,
    config: gitterm_core::chat::types::AgentBackendConfig,
}
impl Controller {
    fn new() -> Self {
        let mut adapter = ChatAdapter::default();
        let target = crate::sessions::fresh_target();
        let source = adapter.begin_runtime(target.clone());
        adapter.seed_launch_settings(&gitterm_gpui_chat::composer::LaunchSettings::default());
        Self {
            adapter,
            target,
            source,
            runtime: None,
            ready: false,
            just_spawned: false,
            live: false,
            remote: false,
            message: 0,
            chat_facts: Default::default(),
            correlations: HashMap::new(),
            config: resume::default_config(),
        }
    }
    fn initialize_checkout(&mut self, path: PathBuf) {
        let effect = self.adapter.choose_checkout(
            self.source.clone(),
            self.target.clone(),
            gitterm_core::chat::state::CheckoutContext {
                choices: vec![path.clone()],
                locked_reason: None,
                process_running: false,
            },
            path,
        );
        if let gitterm_core::chat::state::Effect::CheckoutBound { runtime, .. } = effect {
            self.source = runtime;
        }
    }
    fn seed_launch(&mut self, settings: &gitterm_gpui_chat::composer::LaunchSettings) {
        self.config =
            if let gitterm_core::chat::types::AgentBackendConfig::Acp { agent, .. } = self.config {
                gitterm_core::chat::types::AgentBackendConfig::Acp {
                    agent,
                    model: settings.model.clone(),
                    mode: Some(settings.permission_mode.clone()),
                    effort: settings.effort.clone(),
                }
            } else {
                gitterm_core::chat::types::AgentBackendConfig::Claude {
                    model: settings.model.clone(),
                    permission_mode: Some(settings.permission_mode.clone()),
                    effort: settings.effort.clone(),
                }
            };
        self.adapter.seed_launch_settings(settings);
    }
    /// Claude keys each message by this id. A per-launch counter repeated
    /// after a restart and Claude silently skipped the repeat (a lost message,
    /// 2026-11-30); Iced uses a fresh UUID per message, so GPUI does too.
    fn next_message_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }
    #[cfg(test)]
    fn dispatch(&mut self, intent: ChatIntent) -> (Receipt, Update) {
        self.dispatch_from(
            intent,
            gitterm_core::chat_facts::runtime::PromptSource::Human,
        )
    }
    fn dispatch_from(
        &mut self,
        intent: ChatIntent,
        source: gitterm_core::chat_facts::runtime::PromptSource,
    ) -> (Receipt, Update) {
        let prompt = match &intent {
            ChatIntent::Send { text, .. } => Some(text.clone()),
            _ => None,
        };
        let answer = match &intent {
            ChatIntent::Answer { answer, .. } => answer.as_ref(),
            intent => intent,
        };
        if !self.remote
            && !self.live
            && matches!(
                answer,
                ChatIntent::Permission {
                    decision: gitterm_gpui_chat::PermissionDecision::AllowAlways { .. },
                    ..
                }
            )
        {
            return (
                Receipt::rejected("Allow and remember · not available in preview"),
                Update::default(),
            );
        }
        self.message += 1;
        let facts = Admission {
            authority: session::State {
                target: self.target.clone(),
                control: session::TurnControl::Harness,
                task_live: false,
                last_tab: false,
            },
            config: self.config.clone(),
            process_running: (self.ready || self.live) && self.runtime.is_some(),
            just_spawned: self.live && self.just_spawned,
            message_id: self.next_message_id(),
        };
        let prepared = match self.adapter.admit(intent, facts) {
            Ok(prepared) => prepared,
            Err(receipt) => return (receipt, Update::default()),
        };
        let correlation = CommandCorrelation(self.message);
        if self
            .runtime
            .as_ref()
            .is_some_and(|r| r.supports_correlation())
        {
            self.correlations.insert(correlation, prepared.id());
        }
        let runtime = self.runtime.as_ref();
        let uncorrelated = self.remote
            || (self.live
                && matches!(
                    self.config.backend(),
                    gitterm_core::chat::types::AgentBackend::Acp(_)
                ));
        let result = self
            .adapter
            .execute(prepared, &self.target, now_ms(), |command| {
                let runtime = runtime.ok_or_else(|| "No preview runtime".to_string())?;
                if uncorrelated {
                    runtime.send(command)
                } else {
                    runtime.send_correlated(command, correlation)
                }
            });
        if !self
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.supports_correlation())
            || !matches!(
                result.0.state,
                gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
            )
        {
            self.correlations.remove(&correlation);
        }
        if result.0.state == gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted
            && let Some(text) = prompt
        {
            self.just_spawned = false;
            self.chat_facts.observe_prompt(&text, source);
        }
        result
    }
    fn apply_runtime_outcome(
        &mut self,
        source: &RuntimeStamp,
        event: RuntimeEvent,
    ) -> Option<Update> {
        if !self.adapter.state().accepts_stream(source, &self.target) {
            return None;
        }
        let event = match event {
            RuntimeEvent::Harness(event) => event,
            RuntimeEvent::CommandOutcome {
                correlation,
                outcome,
            } => {
                let id = self.correlations.remove(&correlation)?;
                let outcome = match outcome {
                    DeliveryOutcome::Written => {
                        gitterm_gpui_chat::adapter::DeliveryOutcome::Written
                    }
                    DeliveryOutcome::Rejected(error) => {
                        gitterm_gpui_chat::adapter::DeliveryOutcome::Rejected(error)
                    }
                    DeliveryOutcome::Uncertain(error) => {
                        gitterm_gpui_chat::adapter::DeliveryOutcome::Uncertain(error)
                    }
                };
                let receipt = self.adapter.delivery(id, &self.target, outcome)?;
                return Some(Update {
                    receipts: vec![receipt],
                    ..Update::default()
                });
            }
        };
        if let HarnessEvent::HistoryReplayed { entries } = event {
            return self.apply_acp_history(source, entries, &[]);
        }
        let config = &mut self.config;
        let mut observe = |_: &AgentEvent, effects: &gitterm_core::chat::state::EventEffects| {
            use gitterm_core::chat::types::{AgentBackendConfig, SettingChange};
            if let AgentBackendConfig::Claude {
                model,
                permission_mode,
                effort,
            }
            | AgentBackendConfig::Acp {
                model,
                mode: permission_mode,
                effort,
                ..
            } = config
            {
                match &effects.settings_changed {
                    Some(SettingChange::Model(value)) => model.clone_from(value),
                    Some(SettingChange::Mode(value)) => *permission_mode = Some(value.clone()),
                    Some(SettingChange::Effort(value)) => effort.clone_from(value),
                    None => {}
                }
            }
        };
        // The initialize reply is an authoritative mode acknowledgement too.
        if let HarnessEvent::Ready {
            permission_mode: Some(mode),
            ..
        } = &event
        {
            self.adapter.receive(
                source,
                &self.target,
                AgentEvent::Harness(HarnessEvent::PermissionModeChanged(mode.clone())),
                Some(now_ms()),
                &mut observe,
            );
        }
        let ready = matches!(event, HarnessEvent::Ready { .. });
        let exited = matches!(event, HarnessEvent::ProcessExited { .. });
        let update = self.adapter.receive(
            source,
            &self.target,
            AgentEvent::Harness(event),
            Some(now_ms()),
            observe,
        )?;
        if ready {
            self.ready = true;
        }
        if exited {
            self.ready = false;
        }
        Some(update)
    }
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct RosterProjection {
    pub ready: bool,
    pub archive_ids: Vec<String>,
    pub rows: Vec<gitterm_gpui_chat::model::roster::RosterEntry>,
    pub cards: Vec<gitterm_gpui_chat::delegation::DelegationCard>,
}
/// Only records used by this chat, plus each worker's effective live tab state.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct RosterInputs {
    pub ready: bool,
    pub tasks: Vec<gitterm_core::tasks::TaskRecord>,
    pub workers: Vec<gitterm_core::tasks::Delegation>,
    pub tabs: HashMap<String, gitterm_core::delegations::WorkerTab>,
    pub archive_candidates: HashSet<String>,
    pub queued_limit_labels: HashMap<String, String>,
}
impl RosterInputs {
    pub fn changed(
        previous: Option<&Self>,
        workers: &[&gitterm_core::tasks::Delegation],
        tasks: &[(usize, &gitterm_core::tasks::TaskRecord)],
        tabs: HashMap<&str, gitterm_core::delegations::WorkerTab>,
        archive_candidates: HashSet<&str>,
        queued_limit_labels: HashMap<&str, &str>,
    ) -> Option<Self> {
        if previous.is_some_and(|previous| {
            previous.ready
                && previous.queued_limit_labels.len() == queued_limit_labels.len()
                && queued_limit_labels.iter().all(|(id, label)| {
                    previous.queued_limit_labels.get(*id).map(String::as_str) == Some(*label)
                })
                && previous.archive_candidates.len() == archive_candidates.len()
                && archive_candidates
                    .iter()
                    .all(|id| previous.archive_candidates.contains(*id))
                && previous.workers.iter().eq(workers.iter().copied())
                && previous
                    .tasks
                    .iter()
                    .eq(tasks.iter().map(|(_, task)| *task))
                && previous.tabs.len() == tabs.len()
                && tabs
                    .iter()
                    .all(|(id, tab)| previous.tabs.get(*id) == Some(tab))
        }) {
            return None;
        }
        #[cfg(test)]
        crate::roster_sync_tests::INPUT_CLONES
            .set(crate::roster_sync_tests::INPUT_CLONES.get() + 1);
        Some(Self {
            ready: true,
            archive_candidates: archive_candidates.into_iter().map(str::to_owned).collect(),
            queued_limit_labels: queued_limit_labels
                .into_iter()
                .map(|(id, label)| (id.to_owned(), label.to_owned()))
                .collect(),
            workers: workers.iter().copied().cloned().collect(),
            tasks: tasks.iter().map(|(_, task)| (*task).clone()).collect(),
            tabs: tabs
                .into_iter()
                .map(|(id, tab)| (id.to_owned(), tab))
                .collect(),
        })
    }

    #[cfg(test)]
    pub fn new(
        tasks: &[gitterm_core::tasks::TaskRecord],
        workers: &[gitterm_core::tasks::Delegation],
        tab: impl Fn(&gitterm_core::tasks::Delegation) -> gitterm_core::delegations::WorkerTab,
    ) -> Self {
        let task_ids: std::collections::HashSet<_> = workers
            .iter()
            .filter_map(|worker| match &worker.child {
                gitterm_core::tasks::DelegationChild::TaskSession { task_id, .. } => Some(task_id),
                _ => None,
            })
            .collect();
        Self {
            ready: true,
            tasks: tasks
                .iter()
                .filter(|task| task_ids.contains(&task.task_id))
                .cloned()
                .collect(),
            workers: workers.to_vec(),
            archive_candidates: HashSet::new(),
            queued_limit_labels: HashMap::new(),
            tabs: workers
                .iter()
                .map(|worker| (worker.delegation_id.clone(), tab(worker)))
                .collect(),
        }
    }
}

/// Runtime chunks notify ChatPane too; only these host roster inputs invalidate it.
#[derive(PartialEq)]
pub(crate) struct RosterActivity {
    uid: String,
    session_id: Option<String>,
    cwd: PathBuf,
    working: bool,
}
impl RosterProjection {
    pub fn new(
        tasks: &[gitterm_core::tasks::TaskRecord],
        workers: &[gitterm_core::tasks::Delegation],
        archive_candidates: &HashSet<String>,
        queued_limit_labels: &HashMap<String, String>,
        tab: impl Fn(&gitterm_core::tasks::Delegation) -> gitterm_core::delegations::WorkerTab,
    ) -> Self {
        let mut archive_ids = Vec::new();
        let rows = crate::project_roster(tasks, workers, &tab, queued_limit_labels, |id| {
            if archive_candidates.contains(id) {
                archive_ids.push(id.to_owned());
            }
        });
        let mut workers: Vec<_> = workers.iter().collect();
        workers.sort_by_key(|worker| {
            std::cmp::Reverse(gitterm_core::work::summary::parse_stamp(&worker.created_at))
        });
        let cards = workers
            .into_iter()
            .map(|worker| {
                let task = match &worker.child {
                    gitterm_core::tasks::DelegationChild::TaskSession { task_id, .. } => {
                        tasks.iter().find(|task| &task.task_id == task_id)
                    }
                    _ => None,
                };
                gitterm_gpui_chat::delegation::DelegationCard {
                    delegation: worker.clone(),
                    activity: None,
                    held: false,
                    checkout_head: None,
                    worker: matches!(
                        worker.child,
                        gitterm_core::tasks::DelegationChild::TaskSession { .. }
                    )
                    .then(|| {
                        gitterm_core::delegations::worker_card_info(worker, task, tab(worker))
                    }),
                }
            })
            .collect();
        Self {
            ready: true,
            rows,
            cards,
            archive_ids,
        }
    }
}

/// Each card's delegation id and record state, in roster order.
pub(crate) fn card_states(
    cards: &[gitterm_gpui_chat::delegation::DelegationCard],
) -> Vec<(String, String)> {
    cards
        .iter()
        .map(|card| {
            (
                card.delegation.delegation_id.clone(),
                card.delegation.status.label().to_owned(),
            )
        })
        .collect()
}

/// `cards` with `held` set on those whose delegation id is in `held`.
pub(crate) fn with_held(
    cards: &[gitterm_gpui_chat::delegation::DelegationCard],
    held: &std::collections::HashSet<String>,
) -> Vec<gitterm_gpui_chat::delegation::DelegationCard> {
    cards
        .iter()
        .cloned()
        .map(|mut card| {
            card.held = held.contains(&card.delegation.delegation_id);
            card
        })
        .collect()
}

struct DeferredLive {
    services: gitterm_core::preview::service::ServiceContext,
    caller: String,
    workspace: Option<crate::data::WorkspaceId>,
    settings: Rc<std::cell::RefCell<gitterm_gpui_chat::composer::LaunchSettings>>,
}

enum SavedLocalOpen {
    Attaching(Arc<crate::local_agent::ReadyAccess>),
    Failed(Arc<crate::local_agent::ReadyAccess>),
}

// An attach can change SavedLocalOpen while the history task is waiting.
struct SavedHistoryRetry {
    access: Arc<crate::local_agent::ReadyAccess>,
    ticket: gitterm_core::chat::state::HistoryTicket,
}

pub(crate) struct ChatPane {
    controller: Controller,
    host_delivery_closing: bool,
    /// Runtime UI tab ownership survives provider/chat identity resets.
    tab_context: Option<(crate::WorkspaceId, crate::data::SessionId)>,
    checkout_context: Option<gitterm_core::chat::types::CheckoutContext>,
    #[cfg(test)]
    pub(crate) notification_attention: crate::notifications::ChatAttention,
    deferred_live: Option<DeferredLive>,
    remote: Option<remote::Binding>,
    durable_open_saved: bool,
    attach_after_save: bool,
    send_after_save: Option<(ChatIntent, gitterm_core::chat_facts::runtime::PromptSource)>,
    discarding_unconfirmed_launch: bool,
    #[cfg(unix)]
    preview_start: Option<gpui::Task<()>>,
    #[cfg(unix)]
    preview_root: Option<Arc<gitterm_core::preview::Preview>>,
    durable_open_save: Option<gpui::Task<()>>,
    guidelines_status: Option<std::sync::mpsc::Receiver<bool>>,
    live_claim: Option<Arc<provider::ConversationClaim>>,
    live_tab: Option<resume::LiveTab>,
    resume_error: Option<String>,
    rejected_agent_open: bool,
    failed_agent_open: Option<String>,
    awaiting_resume: bool,
    history_loading: bool,
    pending_fresh_start: Option<gitterm_core::chat::types::FreshStartView>,
    saved_history_retry: Option<SavedHistoryRetry>,
    saved_local_open: Option<SavedLocalOpen>,
    deferred_history: Option<gitterm_core::chat::types::AgentBackendConfig>,
    defaults_loading: bool,
    persisted_id: Option<String>,
    _history_load: Option<gpui::Task<()>>,
    saved: SavedChat,
    acp_visible: tokio::sync::watch::Sender<bool>,
    external_runs_visible: bool,
    pending_external_runs:
        std::collections::BTreeMap<String, gitterm_core::chat::external::RunView>,
    hidden_external_runs_exit: Option<i64>,
    #[cfg(test)]
    acp_attention_owner: Option<gpui::EntityId>,
    acp_read_only: Option<String>,
    view: Entity<ChatView>,
    pending: Vec<Update>,
    shutdown: Arc<RuntimeShutdown>,
    /// The roster's cards as last projected, before `held` is applied.
    cards: Vec<gitterm_gpui_chat::delegation::DelegationCard>,
    cards_ready: bool,
    roster_archive_ids: Vec<String>,
    roster_archive_pending: bool,
    /// Delegations whose result waits for this chat's turn end.
    held: std::collections::HashSet<String>,
    /// The cards' ids and states when the checkout's HEAD was last read.
    head_read_for: Vec<(String, String)>,
    _head_load: Option<gpui::Task<()>>,
    _release: gpui::Subscription,
    _roster_subscription: gpui::Subscription,
    _delegation_subscription: gpui::Subscription,
    _review_subscription: gpui::Subscription,
    _review_context_load: Option<gpui::Task<()>>,
    pub(crate) find_revision: u64,
}
impl EventEmitter<SavedChat> for ChatPane {}
impl EventEmitter<gitterm_gpui_chat::model::roster::RosterOutcome> for ChatPane {}
pub(crate) struct TurnEnded;
impl EventEmitter<TurnEnded> for ChatPane {}
impl ChatPane {
    pub(crate) fn set_acp_visible(&self, visible: bool) {
        self.acp_visible.send_if_modified(|previous| {
            let changed = *previous != visible;
            *previous = visible;
            changed
        });
    }

    pub(crate) fn set_chat_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.is_live_acp() {
            self.set_acp_visible(visible);
        }
        if self.external_runs_visible == visible {
            return;
        }
        self.external_runs_visible = visible;
        if !visible {
            self.cancel_saved_history_retry();
        }
        let runs = visible.then(|| {
            let mut runs: Vec<_> = std::mem::take(&mut self.pending_external_runs)
                .into_values()
                .collect();
            runs.sort_by(|a, b| (a.started_at_ms, &a.key).cmp(&(b.started_at_ms, &b.key)));
            (self.hidden_external_runs_exit.take(), runs)
        });
        self.view.update(cx, |view, cx| {
            view.set_external_runs_visible(visible, cx);
            if let Some((exit, runs)) = runs {
                if let Some(at_ms) = exit {
                    view.finish_external_runs(at_ms, cx);
                }
                view.set_external_runs(runs, cx);
            }
        });
    }

    pub(crate) fn focus_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(unix)]
        if self.controller.runtime.is_none()
            && self.preview_start.is_none()
            && let Some(preview) = self.preview_root.clone()
        {
            self.connect_preview_agent(preview, cx);
        }
        self.view
            .update(cx, |view, cx| view.focus_composer(window, cx));
    }

    pub(crate) fn tab_context(&self) -> Option<(crate::WorkspaceId, crate::data::SessionId)> {
        self.tab_context
    }

    pub(crate) fn attach_adopted_task(
        &mut self,
        tab: &gitterm_core::workspace_config::WorkspaceTabConfig,
        cx: &mut Context<Self>,
    ) {
        self.controller.target.task_id.clone_from(&tab.task_id);
        self.controller
            .target
            .task_session_id
            .clone_from(&tab.task_session_id);
        self.controller.source.target = self.controller.target.clone();
        if let Some(live) = &mut self.live_tab {
            live.tab.task_id.clone_from(&tab.task_id);
            live.tab.task_session_id.clone_from(&tab.task_session_id);
        }
        self.changed(cx);
    }

    pub(crate) fn bind_tab_context(
        &mut self,
        workspace: crate::WorkspaceId,
        session: crate::data::SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.tab_context != Some((workspace, session)) {
            self.tab_context = Some((workspace, session));
            self.publish_checkout_context(cx);
            cx.notify();
        }
    }

    fn publish_checkout_context(&self, cx: &mut Context<Self>) {
        let Some((workspace, session)) = self.tab_context else {
            return;
        };
        let Some(context) = self.checkout_context.clone() else {
            return;
        };
        let chat = cx.entity().downgrade();
        cx.defer(move |cx| {
            let Some(chat) = chat.upgrade() else { return };
            let chat = chat.read(cx);
            if chat.tab_context != Some((workspace, session))
                || chat.checkout_context.as_ref() != Some(&context)
            {
                return;
            }
            if let Some(owner) = cx
                .try_global::<crate::work_sidebar::IcedWorkSource>()
                .and_then(|source| source.owner.upgrade())
            {
                owner.update(cx, |owner, cx| {
                    owner.apply_session_checkout(workspace, session, context, cx)
                });
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn conversation_events(&self) -> &[AgentEvent] {
        &self.controller.adapter.state().conversation
    }

    #[cfg(feature = "stt")]
    pub(crate) fn dictation_view(&self) -> Entity<ChatView> {
        self.view.clone()
    }
    #[cfg(test)]
    pub(crate) fn test_cards(&self) -> &[gitterm_gpui_chat::delegation::DelegationCard] {
        &self.cards
    }
    #[cfg(test)]
    pub(crate) fn test_view(&self) -> Entity<ChatView> {
        self.view.clone()
    }
    pub(crate) fn set_width(
        &mut self,
        width: gitterm_core::settings::ChatWidth,
        cx: &mut Context<Self>,
    ) {
        self.view.update(cx, |view, cx| view.set_width(width, cx));
        cx.notify();
    }
    pub fn new(
        shutdown: Arc<RuntimeShutdown>,
        preview: Arc<gitterm_core::preview::Preview>,
        cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_defaults(shutdown, preview, cwd, true, window, cx)
    }

    fn new_with_defaults(
        shutdown: Arc<RuntimeShutdown>,
        preview: Arc<gitterm_core::preview::Preview>,
        cwd: PathBuf,
        load_defaults: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut controller = Controller::new();
        let policy = policy::current(preview.clone(), cx);
        controller.live = matches!(policy, policy::ChatLaunchPolicy::Live { .. });
        let saved = SavedChat {
            uid: controller.target.session_uid.clone(),
            cwd,
            provider: preview.provider(),
            session_id: None,
            records: vec![],
        };
        controller.initialize_checkout(saved.cwd.clone());
        let view = cx.new(|cx| {
            let mut view = ChatView::new(vec![], window, cx);
            view.set_appearance(crate::theme::chat_appearance(cx), cx);
            view.set_width(crate::theme::chat_width(cx), cx);
            view.set_preview(cx);
            view.set_backend(gitterm_core::chat::types::AgentBackend::Claude, cx);
            view.set_checkout(saved.cwd.clone(), cx);
            if controller.live && load_defaults {
                let selection = controls::new_chat_selection(cx);
                view.set_live_launch_settings(&selection, cx);
                controller.seed_launch(&selection);
            } else if !controller.live {
                view.set_read_only(Some("Preview activation unavailable".into()), cx);
            }
            view
        });
        Self::subscribe_controls(&view, cx);
        let roster_subscription = Self::forward_roster(&view, cx);
        let delegation_subscription = Self::handle_delegation(&view, cx);
        view.update(cx, |view, cx| {
            view.set_dismiss_gate(dismiss_gate(controller.live), cx);
            if controller.live {
                view.set_live_permissions(cx);
                view.enable_delegation_actions(cx);
            }
        });
        let review_subscription = Self::handle_review(&view, saved.cwd.clone(), window, cx);
        let callback = Self::intent_callback(cx.weak_entity());
        view.update(cx, |view, cx| view.set_intent_callback(callback, cx));
        let source = checkout::source(
            saved.cwd.clone(),
            cx.try_global::<crate::work_sidebar::IcedWorkSource>()
                .map(|source| source.config.clone()),
        );
        view.update(cx, |view, cx| view.set_checkout_source(source, cx));
        // The caller is this pane's target, fixed here before the gate and
        // launch run; nothing later can re-attribute the chat's task or
        // browser calls.
        let (deferred_live, preview) = match policy {
            policy::ChatLaunchPolicy::Live { services } => (
                Some(DeferredLive {
                    services,
                    caller: controller.target.session_uid.clone(),
                    workspace: cx
                        .try_global::<crate::work_sidebar::IcedWorkSource>()
                        .and_then(|source| source.owner.upgrade())
                        .and_then(|owner| owner.read(cx).model.active()),
                    settings: view.read(cx).launch_settings_handle(),
                }),
                None,
            ),
            policy::ChatLaunchPolicy::Preview(preview) => (None, Some(preview)),
        };
        let mut pane = Self {
            controller,
            host_delivery_closing: false,
            tab_context: None,
            checkout_context: None,
            deferred_live,
            remote: None,
            durable_open_saved: false,
            attach_after_save: false,
            send_after_save: None,
            discarding_unconfirmed_launch: false,
            #[cfg(unix)]
            preview_start: None,
            #[cfg(unix)]
            preview_root: None,
            durable_open_save: None,
            #[cfg(test)]
            notification_attention: Default::default(),
            guidelines_status: None,
            live_claim: None,
            live_tab: None,
            resume_error: None,
            rejected_agent_open: false,
            failed_agent_open: None,
            awaiting_resume: false,
            history_loading: false,
            pending_fresh_start: None,
            saved_history_retry: None,
            saved_local_open: None,
            deferred_history: None,
            defaults_loading: false,
            persisted_id: None,
            _history_load: None,
            saved,
            acp_visible: tokio::sync::watch::channel(false).0,
            external_runs_visible: false,
            pending_external_runs: Default::default(),
            hidden_external_runs_exit: None,
            #[cfg(test)]
            acp_attention_owner: None,
            acp_read_only: None,
            view,
            pending: vec![],
            shutdown,
            cards: vec![],
            cards_ready: false,
            roster_archive_ids: Vec::new(),
            roster_archive_pending: false,
            held: Default::default(),
            head_read_for: vec![],
            _head_load: None,
            _release: cx.on_release(|pane, cx| pane.quit_runtime(cx)),
            _roster_subscription: roster_subscription,
            _delegation_subscription: delegation_subscription,
            _review_subscription: review_subscription,
            _review_context_load: None,
            find_revision: 0,
        };
        if pane.controller.live {
            pane.init_live_tab(cx);
            if load_defaults {
                pane.load_launch_defaults(false, cx);
            }
        }
        if let Some(preview) = preview {
            pane.connect_preview_agent(preview, cx);
        }
        pane
    }

    fn connect_preview_agent(
        &mut self,
        preview: Arc<gitterm_core::preview::Preview>,
        cx: &mut Context<Self>,
    ) {
        #[cfg(unix)]
        {
            self.preview_root = Some(preview.clone());
            let root = preview.root().to_path_buf();
            let cwd = self.saved.cwd.clone();
            let uid = self.controller.target.session_uid.clone();
            self.view.update(cx, |view, cx| {
                view.set_read_only(Some("Starting Claude Preview agent".into()), cx);
            });
            let launch = cx.background_executor().spawn(preview_agent::launch(
                crate::preview_launch::Launcher::current(cx),
                root,
                cwd,
                uid,
                Default::default(),
            ));
            self.preview_start = Some(cx.spawn(async move |pane, cx| {
                let result = launch.await;
                let _ = pane.update(cx, |pane, cx| {
                    pane.preview_start = None;
                    if pane.controller.runtime.is_some() {
                        return;
                    }
                    match result {
                        Ok(Some((mut runtime, events))) => {
                            let ended = runtime._preview_agent.as_mut().and_then(|agent| agent.ended.take());
                            pane.controller.remote = true;
                            pane.attach_runtime(runtime, events, cx);
                            let source = pane.controller.source.clone();
                            if let Some(ended) = ended {
                                cx.spawn(async move |pane, cx| {
                                    let _ = ended.await;
                                    let _ = pane.update(cx, |pane, cx| {
                                        if pane.controller.source == source && pane.controller.runtime.is_some() {
                                            pane.shutdown_runtime(cx);
                                            pane.view.update(cx, |view, cx| {
                                                view.set_read_only(Some("Claude Preview agent stopped. Reopen this chat to start it again.".into()), cx);
                                            });
                                        }
                                    });
                                }).detach();
                            }
                        }
                        Ok(None) => pane.view.update(cx, |view, cx| {
                            view.set_read_only(Some(crate::preview_launch::NEEDS_AGENT.into()), cx);
                        }),
                        Err(error) => pane.view.update(cx, |view, cx| {
                            view.set_status_error(
                                format!("Claude Preview agent unavailable: {error:#}"),
                                cx,
                            );
                        }),
                    }
                });
            }));
        }
        #[cfg(not(unix))]
        {
            let _ = preview;
            self.view.update(cx, |view, cx| {
                view.set_status_error(
                    "Claude Preview agent is unavailable on this platform".into(),
                    cx,
                )
            });
        }
    }

    /// Shell navigation subscribes to ChatPane's typed roster events. The view
    /// has already hidden Dismiss locally; Open retains the host's worker id.
    fn forward_roster(view: &Entity<ChatView>, cx: &mut Context<Self>) -> gpui::Subscription {
        cx.subscribe(
            view,
            |pane, _, outcome: &gitterm_gpui_chat::model::roster::RosterOutcome, cx| {
                if *outcome == gitterm_gpui_chat::model::roster::RosterOutcome::ArchiveStopped {
                    pane.archive_roster_workers(cx);
                } else {
                    cx.emit(outcome.clone());
                }
            },
        )
    }
    fn handle_delegation(view: &Entity<ChatView>, cx: &mut Context<Self>) -> gpui::Subscription {
        cx.subscribe(
            view,
            |pane, _, action: &gitterm_gpui_chat::interactions::TranscriptAction, cx| {
                let tab_id = pane.target().tab_id;
                let action = action.clone();
                // The host may synchronously submit into this pane. Release both
                // the view and pane updates before asking it to execute the action.
                cx.defer(move |cx| {
                    if let Some(host) = cx
                        .try_global::<crate::task_host::GpuiTaskHost>()
                        .map(|h| h.0.clone())
                    {
                        host.update(cx, |host, cx| host.card_action(tab_id, action, cx));
                    }
                });
            },
        )
    }
    /// The popover emits requests only. Preview cannot start a runner or mutate
    /// Iced's task store, so rejection leaves its inputs and chat draft intact.
    fn handle_review(
        view: &Entity<ChatView>,
        _cwd: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Subscription {
        cx.subscribe_in(
            view,
            window,
            move |pane, view, outcome: &gitterm_gpui_chat::review::ReviewOutcome, window, cx| {
                use gitterm_gpui_chat::review::ReviewOutcome;
                match outcome {
                    ReviewOutcome::Submit { kind, scope, note } => {
                        pane.submit_review(*kind, scope.clone(), note.clone(), view, window, cx);
                    }
                    ReviewOutcome::ContextRequested => {
                        pane.request_review_context(view, window, cx);
                    }
                }
            },
        )
    }

    fn request_review_context(
        &mut self,
        view: &Entity<ChatView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::remote::{protocol::v6::RepoReviewContextRequest, repo};
        use gitterm_gpui_chat::review::ReviewContext;

        let checkout = self.saved.cwd.clone();
        let tab = self.tab_context;
        let config = cx
            .try_global::<crate::stage4_live::Stage4Live>()
            .map(|live| live.settings().review.clone());
        let preview_source = if config.is_none() && !self.controller.live {
            cx.try_global::<crate::work_sidebar::IcedWorkSource>()
                .map(|source| source.config.clone())
        } else {
            None
        };
        let launch = (|| {
            let (workspace, _) = tab.ok_or("Review context needs an admitted workspace")?;
            let owner = cx
                .try_global::<crate::work_sidebar::IcedWorkSource>()
                .and_then(|work| work.owner.upgrade())
                .ok_or("Review context needs the owning agent")?;
            let owner = owner.read(cx);
            let executor = owner.repo_executor().ok_or("Review agent is unavailable")?;
            let scope = owner.repo_scope(workspace, cx)?;
            Ok::<_, String>((executor, scope))
        })();
        let view = view.downgrade();
        // Reopening replaces the waiting task before the new response is applied.
        self._review_context_load = Some(cx.spawn_in(window, async move |pane, cx| {
            let result = match launch {
                Ok((executor, scope)) => {
                    let path = checkout.to_string_lossy().into_owned();
                    executor
                        .spawn(async move {
                            let mut client = scope.client().await.map_err(repo::message)?;
                            let mut request = scope
                                .request(RepoReviewContextRequest {
                                    workspace_uid: scope.workspace_uid.clone(),
                                    checkout: path,
                                })
                                .map_err(repo::message)?;
                            request.set_timeout(std::time::Duration::from_secs(10));
                            let response = client
                                .review_context(request)
                                .await
                                .map_err(repo::message)?;
                            Ok(response.into_inner())
                        })
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|result| result)
                }
                Err(error) => Err(error),
            };
            let config = match (config, preview_source) {
                (Some(config), _) => config,
                (None, Some(source)) => {
                    cx.background_executor()
                        .spawn(async move {
                            crate::workspace_config::load_iced_settings_from(&source).review
                        })
                        .await
                }
                (None, None) => Default::default(),
            };
            let context = match result {
                Ok(row) => ReviewContext {
                    base: row.base,
                    base_source: row.base_source,
                    ahead: row.ahead,
                    head: row.head,
                    dirty: row.dirty,
                    error: row.error,
                    config,
                },
                Err(error) => ReviewContext {
                    error: Some(error),
                    config,
                    ..Default::default()
                },
            };
            let _ = pane.update_in(cx, |pane, window, cx| {
                if pane.saved.cwd == checkout && pane.tab_context == tab {
                    let _ =
                        view.update(cx, |view, cx| view.set_review_context(context, window, cx));
                }
            });
        }));
    }
    fn intent_callback(weak: gpui::WeakEntity<Self>) -> gitterm_gpui_chat::IntentCallback {
        Rc::new(move |intent, cx| {
            weak.update(cx, |pane, cx| pane.dispatch(intent, cx))
                .unwrap_or_else(|_| Receipt::rejected("Preview chat closed"))
        })
    }
    fn dispatch(&mut self, intent: ChatIntent, cx: &mut Context<Self>) -> Receipt {
        self.dispatch_from(
            intent,
            gitterm_core::chat_facts::runtime::PromptSource::Human,
            None,
            cx,
        )
    }
    fn dispatch_from(
        &mut self,
        intent: ChatIntent,
        source: gitterm_core::chat_facts::runtime::PromptSource,
        host: Option<&crate::task_host::TaskHostOwner>,
        cx: &mut Context<Self>,
    ) -> Receipt {
        if let Some(reason) = &self.acp_read_only {
            return Receipt::rejected(reason.clone());
        }
        if self.defaults_loading {
            return Receipt::rejected("Chat settings are still loading");
        }
        if self.history_loading {
            return Receipt::rejected("Saved chat history is still loading");
        }
        if self.is_live_acp()
            && self.controller.runtime.is_none()
            && matches!(&intent, ChatIntent::Send { .. })
        {
            self.resume_error = None;
        }
        if let Some(error) = &self.resume_error {
            return Receipt::rejected(error.clone());
        }
        if !self.is_live_acp()
            && (self.durable_host_workspace_uid().is_some()
                || (self.is_agent_local() && self.live_tab.is_some()))
            && !self.durable_open_saved
            && let ChatIntent::Send { text, images } = &intent
        {
            if text.trim().is_empty() && images.is_empty() {
                return Receipt::rejected("The prompt is empty");
            }
            if let Err(error) = gitterm_core::chat::types::validate_images(images) {
                return Receipt::rejected(error);
            }
            if self.send_after_save.is_some() {
                return Receipt::rejected("A prompt is already waiting for the tab to save");
            }
            if let Err(error) = self.save_durable_open(cx) {
                return Receipt::rejected(format!("Save Claude tab: {error:#}"));
            }
            self.send_after_save = Some((intent, source));
            return Receipt::channel_accepted();
        }
        if self.deferred_live.is_some()
            && self.controller.runtime.is_none()
            && matches!(&intent, ChatIntent::Send { .. })
        {
            if let ChatIntent::Send { text, images } = &intent {
                if text.trim().is_empty() && images.is_empty() {
                    return Receipt::rejected("The prompt is empty");
                }
                if let Err(error) = gitterm_core::chat::types::validate_images(images) {
                    return Receipt::rejected(error);
                }
            }
            if self.controller.live
                && self.controller.config.backend()
                    == gitterm_core::chat::types::AgentBackend::Claude
                && !self.is_remote()
                && crate::local_agent::ready_binding(cx).is_none()
            {
                return Receipt::rejected("GitTerm agent unavailable on this Mac");
            }
            if matches!(
                self.controller.config.backend(),
                gitterm_core::chat::types::AgentBackend::Claude
            ) && self
                .remote
                .as_ref()
                .is_none_or(|binding| binding.agent_local)
                && self.durable_host_workspace_uid().is_none()
            {
                return Receipt::rejected(
                    "The workspace has no stable identity for the GitTerm agent",
                );
            }
            if let Err(error) = self.launch_live(host, cx) {
                self.shutdown_runtime(cx);
                let error = if matches!(
                    self.controller.config.backend(),
                    gitterm_core::chat::types::AgentBackend::Acp(_)
                ) {
                    format!("{error:#}")
                } else {
                    format!("Claude unavailable: {error:#}")
                };
                let view = self.view.clone();
                let status = error.clone();
                cx.defer(move |cx| view.update(cx, |view, cx| view.set_status_error(status, cx)));
                if self.remote.is_none()
                    && let Some(session_id) = self.saved.session_id.clone()
                    && let Ok(query) = crate::content::client::FolderQuery::for_app(cx)
                {
                    let cwd = self.saved.cwd.clone();
                    let error = error.clone();
                    cx.spawn(async move |chat, cx| {
                        let missing = query
                            .read(vec![cwd.clone()], None)
                            .await
                            .ok()
                            .and_then(|mut rows| rows.remove(&cwd))
                            .is_some_and(|fact| fact.is_directory == Some(false));
                        if missing {
                            _ = chat.update(cx, |chat, cx| {
                                if chat.saved.cwd == cwd
                                    && chat.saved.session_id.as_ref() == Some(&session_id)
                                    && chat.controller.runtime.is_none()
                                {
                                    chat.resume_error = Some(error.clone());
                                    chat.view
                                        .update(cx, |view, cx| view.set_read_only(Some(error), cx));
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .detach();
                }
                return Receipt::rejected(error);
            }
        }
        let fresh_command = match &intent {
            ChatIntent::FreshStart => Some(gitterm_core::chat::types::HarnessCommand::FreshStart),
            ChatIntent::ResolveFreshStartPrompt { id, resend } => Some(
                gitterm_core::chat::types::HarnessCommand::ResolveFreshStartPrompt {
                    id: id.clone(),
                    resend: *resend,
                },
            ),
            _ => None,
        };
        if let Some(command) = fresh_command {
            if !self.is_agent_local() {
                return Receipt::rejected("Fresh start requires a local agent-owned Claude chat");
            }
            let Some(runtime) = &self.controller.runtime else {
                return Receipt::rejected("Claude is unavailable");
            };
            return match runtime.send(command) {
                Ok(()) => Receipt::channel_accepted(),
                Err(error) => Receipt::rejected(error),
            };
        }
        let sending = matches!(&intent, ChatIntent::Send { .. });
        let (receipt, update) = self.controller.dispatch_from(intent, source);
        if sending && receipt.state == gitterm_gpui_chat::adapter::ReceiptState::ChannelAccepted {
            #[cfg(test)]
            self.notification_attention.working();
        }
        self.pending.push(update);
        self.changed(cx);
        receipt
    }
    fn launch_live(
        &mut self,
        host: Option<&crate::task_host::TaskHostOwner>,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if matches!(
            self.controller.config.backend(),
            gitterm_core::chat::types::AgentBackend::Acp(_)
        ) {
            return self.launch_acp(cx);
        }
        if self.is_agent_local() {
            let binding = crate::local_agent::ready_binding(cx)
                .context("Agent unavailable on this Mac. Retry once the GitTerm agent is ready.")?;
            self.remote = Some(binding);
            self.controller.remote = true;
        }
        self.launch_remote(None, host, cx)
    }
    #[cfg(test)]
    pub(crate) fn submit_prompt(&mut self, text: String, cx: &mut Context<Self>) -> Receipt {
        self.dispatch_from(
            ChatIntent::Send {
                text,
                images: vec![],
            },
            gitterm_core::chat_facts::runtime::PromptSource::Application,
            None,
            cx,
        )
    }
    pub fn history(
        shutdown: Arc<RuntimeShutdown>,
        saved: SavedChat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut controller = Controller::new();
        controller.initialize_checkout(saved.cwd.clone());
        let config = cx
            .try_global::<crate::work_sidebar::IcedWorkSource>()
            .and_then(|source| source.owner.upgrade())
            .and_then(|owner| {
                let owner = owner.read(cx);
                let catalog = owner.iced_catalog()?;
                saved_history_config(catalog.workspaces(), saved.session_id.as_deref()).cloned()
            });
        let view = cx.new(|cx| {
            let mut view = ChatView::new(saved.records.clone(), window, cx);
            if let Some(config) = &config {
                view.set_history_config(config, cx);
            }
            view.set_appearance(crate::theme::chat_appearance(cx), cx);
            view.set_width(crate::theme::chat_width(cx), cx);
            view.set_preview(cx);
            view.set_backend(
                config
                    .as_ref()
                    .map_or(gitterm_core::chat::types::AgentBackend::Claude, |config| {
                        config.backend()
                    }),
                cx,
            );
            view.set_read_only(
                Some("Preview history · read only · resume not in preview yet".into()),
                cx,
            );
            view
        });
        Self::subscribe_controls(&view, cx);
        let roster_subscription = Self::forward_roster(&view, cx);
        let delegation_subscription = Self::handle_delegation(&view, cx);
        view.update(cx, |view, cx| {
            view.set_dismiss_gate(dismiss_gate(false), cx)
        });
        let review_subscription = Self::handle_review(&view, saved.cwd.clone(), window, cx);
        Self {
            controller,
            host_delivery_closing: false,
            tab_context: None,
            checkout_context: None,
            deferred_live: None,
            remote: None,
            durable_open_saved: false,
            attach_after_save: false,
            send_after_save: None,
            discarding_unconfirmed_launch: false,
            #[cfg(unix)]
            preview_start: None,
            #[cfg(unix)]
            preview_root: None,
            durable_open_save: None,
            #[cfg(test)]
            notification_attention: Default::default(),
            guidelines_status: None,
            live_claim: None,
            live_tab: None,
            resume_error: None,
            rejected_agent_open: false,
            failed_agent_open: None,
            awaiting_resume: false,
            history_loading: false,
            pending_fresh_start: None,
            saved_history_retry: None,
            saved_local_open: None,
            deferred_history: None,
            defaults_loading: false,
            persisted_id: None,
            _history_load: None,
            saved,
            acp_visible: tokio::sync::watch::channel(false).0,
            external_runs_visible: false,
            pending_external_runs: Default::default(),
            hidden_external_runs_exit: None,
            #[cfg(test)]
            acp_attention_owner: None,
            acp_read_only: None,
            view,
            pending: vec![],
            shutdown,
            cards: vec![],
            cards_ready: false,
            roster_archive_ids: Vec::new(),
            roster_archive_pending: false,
            held: Default::default(),
            head_read_for: vec![],
            _head_load: None,
            _release: cx.on_release(|pane, cx| pane.quit_runtime(cx)),
            _roster_subscription: roster_subscription,
            _delegation_subscription: delegation_subscription,
            _review_subscription: review_subscription,
            _review_context_load: None,
            find_revision: 0,
        }
    }
    pub(crate) fn set_roster(&mut self, projection: RosterProjection, cx: &mut Context<Self>) {
        self.cards_ready = projection.ready;
        self.cards = projection.cards;
        self.show_cards(cx);
        // Iced re-reads HEAD when a delegation finishes and when the page
        // (re)loads with cards; here, when any card appears or changes state.
        let states = card_states(&self.cards);
        if states != self.head_read_for {
            self.head_read_for = states;
            self.refresh_checkout_head(cx);
        }
        self.roster_archive_ids = if self.is_remote() {
            Vec::new()
        } else {
            projection.archive_ids
        };
        self.view.update(cx, |view, cx| {
            view.set_roster_archive_count(self.roster_archive_ids.len(), cx);
            view.set_roster(projection.rows, cx);
        });
    }

    fn archive_roster_workers(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() || self.roster_archive_ids.is_empty() || self.roster_archive_pending {
            return;
        }
        let result = cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .ok_or_else(|| crate::task_host::RECONNECT_AGENT.to_owned())
            .and_then(|host| {
                host.0
                    .read(cx)
                    .archive_worker_tasks(self.roster_archive_ids.clone(), cx)
            });
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                self.show_notice(error, cx);
                return;
            }
        };
        self.roster_archive_pending = true;
        cx.spawn(async move |pane, cx| {
            let result = result.await;
            let _ = pane.update(cx, |pane, cx| {
                pane.roster_archive_pending = false;
                match result {
                    Ok(receipt) if !receipt.errors.is_empty() => pane.show_notice(
                        format!(
                            "Archived {} tasks. {}",
                            receipt.archived.len(),
                            receipt.errors.join("\n")
                        ),
                        cx,
                    ),
                    Err(error) => pane.show_notice(error, cx),
                    Ok(_) => {}
                }
            });
        })
        .detach();
    }

    /// Iced's `refresh_delegation_head`: read the checkout's HEAD off the
    /// main thread, for the cards' "branch has moved" banner. Read-only git;
    /// nothing runs without cards. A failed read is logged, as Iced does.
    fn refresh_checkout_head(&mut self, cx: &mut Context<Self>) {
        if self.is_remote() {
            return;
        }
        if self.cards.is_empty() {
            return;
        }
        let cwd = self.saved.cwd.clone();
        let read = {
            let Some((workspace, _)) = self.tab_context else {
                return;
            };
            let Some(owner) = cx
                .try_global::<crate::work_sidebar::IcedWorkSource>()
                .and_then(|source| source.owner.upgrade())
            else {
                return;
            };
            let owner = owner.read(cx);
            let Ok(scope) = owner.repo_scope(workspace, cx) else {
                return;
            };
            let Some(executor) = owner.repo_executor() else {
                return;
            };
            executor.spawn(async move {
                use gitterm_core::remote::{protocol::v6::RepoListBranchesRequest, repo};
                let request = scope
                    .request(RepoListBranchesRequest {
                        head_only: true,
                        workspace_uid: scope.workspace_uid.clone(),
                        checkout: cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    })
                    .map_err(repo::message)?;
                scope
                    .client()
                    .await
                    .map_err(repo::message)?
                    .list_branches(request)
                    .await
                    .map_err(repo::message)?
                    .into_inner()
                    .head
                    .ok_or("The checkout has no HEAD".into())
            })
        };
        let view = self.view.downgrade();
        self._head_load = Some(cx.spawn(async move |_, cx| {
            let result = read
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            match result {
                Ok(head) => {
                    let _ = view.update(cx, |view, cx| view.set_checkout_head(Some(head), cx));
                }
                Err(error) => eprintln!("[delegation] chat checkout: {error}"),
            }
        }));
    }

    fn show_cards(&self, cx: &mut Context<Self>) {
        if !self.cards_ready {
            return;
        }
        #[cfg(test)]
        crate::roster_sync_tests::CARDS.set(crate::roster_sync_tests::CARDS.get() + 1);
        let cards = with_held(&self.cards, &self.held);
        self.view
            .update(cx, |view, cx| view.set_delegations(cards, cx));
    }

    /// Read-only source for Find's shared Iced projections.
    pub(crate) fn find_source(&self) -> (&gitterm_core::chat::state::State, &[Record]) {
        (self.controller.adapter.state(), &self.saved.records)
    }
    pub(crate) fn move_workspace(
        &mut self,
        previous: &gitterm_core::workspace_config::WorkspaceConfig,
        next: &gitterm_core::workspace_config::WorkspaceConfig,
        id: crate::WorkspaceId,
    ) {
        use gitterm_core::guidelines;
        self.rebind_live_workspace(previous, next);
        if let Some(live) = &mut self.live_tab {
            live.tab.remember_previous_chat_docs(previous);
        }
        if self.controller.config.backend() == gitterm_core::chat::types::AgentBackend::Claude
            && let Some(runtime) = &self.controller.runtime
        {
            let context = self
                .live_tab
                .as_ref()
                .and_then(|live| guidelines::moved_chat_documents_context(next, &live.tab))
                .or_else(|| {
                    guidelines::config_document_places(next)
                        .as_ref()
                        .map(guidelines::documents_note)
                });
            if let Err(error) = runtime
                .send(gitterm_core::chat::types::HarnessCommand::SetWorkspaceContext(context))
            {
                eprintln!("[workspace] cannot update moved chat's workspace context: {error}");
            }
        }
        if let Some(launch) = &mut self.deferred_live {
            launch.workspace = Some(id);
        }
    }
    pub(crate) fn config(&self) -> &gitterm_core::chat::types::AgentBackendConfig {
        &self.controller.config
    }
    pub(crate) fn is_remote(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|binding| !binding.agent_local)
    }
    pub(crate) fn is_agent_local(&self) -> bool {
        if self.is_live_acp() {
            return self.controller.remote;
        }
        if let Some(binding) = &self.remote {
            return binding.agent_local;
        }
        self.controller.live
            && self.controller.config.backend() == gitterm_core::chat::types::AgentBackend::Claude
            && self.live_tab.as_ref().is_some_and(|tab| {
                tab.legacy_session.is_none()
                    && !matches!(
                        tab.location,
                        Some(gitterm_core::remote::config::WorkspaceLocationConfig::RemoteAgent { .. })
                    )
            })
    }
    /// The local agent hosts this chat, attached yet or not. For a Live ACP
    /// chat `is_agent_local` turns true only once the pane attaches (a saved
    /// pane attaches when first shown), but its only launch path is the
    /// workspace's local agent (`launch_acp`), so before then it is no app
    /// caller either.
    pub(crate) fn is_agent_hosted(&self) -> bool {
        self.is_agent_local()
            || (self.is_live_acp()
                && self.live_tab.as_ref().is_some_and(|tab| {
                    tab.legacy_session.is_none()
                        && matches!(
                            tab.location,
                            None | Some(
                                gitterm_core::remote::config::WorkspaceLocationConfig::Local { .. }
                            )
                        )
                }))
    }
    pub(crate) fn cwd(&self) -> &std::path::Path {
        &self.saved.cwd
    }
    /// Iced's `__reviewNote`: why an action was not done, as a warning note
    /// in the transcript.
    pub(crate) fn show_notice(&self, notice: String, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.note_warning(notice, cx));
    }
    #[cfg(test)]
    pub(crate) fn fixture_hosted_acp(
        &mut self,
        workspace: crate::WorkspaceId,
        id: crate::SessionId,
        cx: &mut Context<Self>,
    ) {
        use gitterm_core::chat::types::{AcpAgent, AgentBackendConfig};

        self.controller.live = true;
        self.controller
            .target
            .session_uid
            .clone_from(&self.saved.uid);
        self.controller.config = AgentBackendConfig::Acp {
            agent: AcpAgent::OpenCode,
            model: "fixture".into(),
            mode: None,
            effort: None,
        };
        self.bind_tab_context(workspace, id, cx);
    }

    pub(crate) fn is_working(&self, cx: &gpui::App) -> bool {
        if self.is_live_acp() && !*self.acp_visible.borrow() {
            let owner = cx
                .try_global::<crate::work_sidebar::IcedWorkSource>()
                .and_then(|source| source.owner.upgrade());
            return self
                .tab_context
                .zip(owner)
                .is_some_and(|((workspace, _), owner)| {
                    owner.read(cx).notification_session_running(
                        workspace,
                        &self.controller.target.session_uid,
                    )
                });
        }
        matches!(
            self.controller.adapter.state().state,
            gitterm_core::chat::types::AgentSessionState::Streaming
        )
    }
    pub(crate) fn close_is_working(&self, cx: &gpui::App) -> bool {
        if self.is_working(cx) {
            return true;
        }
        if self.remote.as_ref().is_some_and(|r| !r.agent_local) {
            return false;
        }
        if self.is_agent_local()
            && cx
                .try_global::<crate::task_host::GpuiTaskHost>()
                .is_some_and(|host| host.0.read(cx).agent_chat_busy(&self.target().session_uid))
        {
            return true;
        }
        crate::task_panel::host(cx)
            .and_then(|host| host.store().as_ref())
            .is_some_and(|store| {
                store
                    .delegations_for_parent(&self.target().session_uid)
                    .iter()
                    .any(|d| !d.status.is_final())
            })
    }
    /// The provider chat id Iced keys its turn snapshots by.
    pub(crate) fn chat_session_id(&self) -> Option<String> {
        self.saved.session_id.clone()
    }
    pub(crate) fn roster_activity(&self, cx: &gpui::App) -> RosterActivity {
        RosterActivity {
            uid: self.saved.uid.clone(),
            session_id: self.saved.session_id.clone(),
            cwd: self.saved.cwd.clone(),
            working: self.is_working(cx),
        }
    }
    pub(crate) fn roster_identity(&self) -> (&str, &str, Option<&str>) {
        (
            &self.controller.target.session_uid,
            &self.saved.uid,
            self.saved.session_id.as_deref(),
        )
    }
    pub(crate) fn matches_chat(&self, id: &str) -> bool {
        self.saved.uid == id || self.saved.session_id.as_deref() == Some(id)
    }
    pub fn target(&self) -> session::Target {
        self.target_ref().clone()
    }

    pub(crate) fn target_ref(&self) -> &session::Target {
        &self.controller.target
    }
    #[cfg(test)]
    pub(crate) fn probe_restore_uid(&mut self, uid: String) {
        self.controller.target.session_uid = uid;
    }

    #[cfg(test)]
    pub(crate) fn probe_saved_session_id(&mut self, id: String) {
        self.saved.session_id = Some(id);
    }

    pub fn close(&mut self, cx: &mut Context<Self>) -> bool {
        self.host_delivery_closing = true;
        let agent_owns_recorder =
            self.is_agent_local() && self.controller.runtime.is_some() && self.controller.ready;
        if let Some(runtime) = &self.controller.runtime {
            runtime.close_turn_snapshots();
        }
        if !self.stop_runtime(cx) {
            self.host_delivery_closing = false;
            return false;
        }
        if !agent_owns_recorder && self.acp_read_only.is_none() {
            self.cleanup_turn_snapshots(cx);
        }
        self.view.update(cx, |view, cx| {
            view.set_read_only(Some("Chat closed".into()), cx)
        });
        cx.notify();
        true
    }
    fn stop_agent_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(runtime) = &self.controller.runtime {
            // Let the stream deliver the final exit and keep the launch policy
            // so the composer can continue the same chat on its next send.
            if let Err(error) = runtime.send(gitterm_core::chat::types::HarnessCommand::Shutdown) {
                self.show_notice(format!("Stop Claude chat: {error}"), cx);
            }
        } else {
            if let Err(error) = self.stop_restoring_remote() {
                self.show_notice(format!("Stop Claude chat: {error:#}"), cx);
                return;
            }
            self.attach_after_save = false;
            if self.send_after_save.take().is_some() {
                self.failed_agent_open = Some("Chat stopped before sending".into());
                cx.notify();
            }
        }
    }

    /// Explicit Stop also stops remote chats; app quit only detaches them.
    /// Snapshot deletion belongs to Close/Done, not process teardown.
    pub(crate) fn stop_runtime(&mut self, cx: &mut Context<Self>) -> bool {
        #[cfg(unix)]
        {
            self.preview_start = None;
        }
        let (stopped, label) = if self.is_live_acp() {
            (self.stop_acp(cx), "Stop agent chat")
        } else {
            (self.stop_restoring_remote(), "Stop restoring remote chat")
        };
        if let Err(error) = stopped {
            eprintln!("{label}: {error:#}");
            self.show_notice(format!("{label}: {error:#}"), cx);
            return false;
        }
        self.send_after_save = None;
        self.attach_after_save = false;
        self.deferred_live = None;
        self.deferred_history = None;
        self.saved_local_open = None;
        self.saved_history_retry = None;
        self._history_load = None;
        self.history_loading = false;
        self.live_claim = None;
        #[cfg(test)]
        self.unregister_acp_attention(cx);
        self.controller.ready = false;
        self.shutdown_runtime(cx);
        true
    }
    pub(crate) fn quit_runtime(&mut self, cx: &gpui::App) {
        #[cfg(test)]
        self.unregister_acp_attention(cx);
        #[cfg(unix)]
        {
            self.preview_start = None;
        }
        self._history_load = None;
        self.history_loading = false;
        self.saved_history_retry = None;
        self.deferred_live = None;
        self.deferred_history = None;
        self.saved_local_open = None;
        self.detach_remote_runtime();
        self.shutdown_runtime(cx);
    }
    pub(crate) fn detach_for_move(&mut self, cx: &gpui::App) {
        self.detach_remote_runtime();
        if self.controller.remote {
            // The old port can no longer send. Release its claim before the new pane attaches,
            // even if GPUI or the shutdown queue still retains this pane/runtime for a frame.
            if let Some(runtime) = self.controller.runtime.as_mut() {
                runtime._conversation = None;
            }
            self.live_claim = None;
        }
        self.quit_runtime(cx);
    }
    fn detach_remote_runtime(&mut self) {
        if self.controller.remote
            && let Some(runtime) = self.controller.runtime.as_mut()
        {
            runtime.request_shutdown(); // Closing this port makes the queued Shutdown a no-op.
        }
    }
    pub(crate) fn shutdown_runtime(&mut self, cx: &gpui::App) {
        self.revoke_app_caller(cx);
        self.enqueue_shutdown();
    }
    /// Only app callers hold app authority; an agent-hosted chat's caller
    /// belongs to its registration.
    fn revoke_app_caller(&self, cx: &gpui::App) {
        if !self.is_agent_hosted() {
            crate::task_host::revoke_app_chat(&self.controller.target.session_uid, cx);
        }
    }
    fn enqueue_shutdown(&mut self) {
        self.controller.ready = false;
        if let Some(mut runtime) = self.controller.runtime.take() {
            if self.controller.remote {
                // Iced sends Stop then drops the handle. Closing the port lets
                // core bound delivery on a lost connection instead of reaping forever.
                let command = if self.host_delivery_closing {
                    gitterm_core::chat::types::HarnessCommand::CloseTab
                } else {
                    gitterm_core::chat::types::HarnessCommand::Shutdown
                };
                let _ = runtime.send(command);
                runtime.request_shutdown();
            }
            if let Err(runtime) = self.shutdown.enqueue(runtime) {
                self.controller.runtime = Some(runtime);
                eprintln!(
                    "Close preview Claude: shutdown queue stopped; retaining runtime ownership"
                );
            }
        }
    }
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.find_revision = self.find_revision.wrapping_add(1);
        if let Some(id) = self.controller.adapter.state().session_id.clone() {
            self.saved.session_id = Some(id);
        }
        if !self.controller.live {
            self.saved.records = self.project_records();
            cx.emit(self.saved.clone());
        } else if !self.is_live_acp()
            && self.controller.config.backend() != gitterm_core::chat::types::AgentBackend::Claude
        {
            self.saved.records = self.project_records();
        }
        cx.notify();
    }
    fn project_records(&self) -> Vec<Record> {
        self.controller
            .adapter
            .state()
            .conversation
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Harness(event) => Some(Record {
                    at_ms: None,
                    entry: Entry::Harness(event.clone()),
                }),
                AgentEvent::Other(value)
                    if value["type"] == "user_prompt" && value.get("images").is_some() =>
                {
                    Some(Record {
                        at_ms: None,
                        entry: match serde_json::from_value(value.clone()) {
                            Ok(prompt) => Entry::SubmittedPrompt(prompt),
                            Err(_) => Entry::Harness(HarnessEvent::Error(
                                "Invalid saved image prompt".into(),
                            )),
                        },
                    })
                }
                AgentEvent::Other(value) if value["type"] == "user_prompt" => {
                    value["text"].as_str().map(|text| Record {
                        at_ms: None,
                        entry: Entry::UserPrompt(text.into()),
                    })
                }
                AgentEvent::Other(value) if value["kind"] == "turn_timing" => Some(Record {
                    at_ms: None,
                    entry: Entry::TurnTiming {
                        start_ms: value["start_ms"].as_u64(),
                        end_ms: value["end_ms"].as_u64(),
                        split_ms: value["split_ms"].as_u64(),
                    },
                }),
                _ => None,
            })
            .collect()
    }

    fn discard_unconfirmed_launch(&mut self, cx: &mut Context<Self>) {
        let Some(runtime) = self.controller.runtime.as_ref() else {
            return;
        };
        match runtime.send(gitterm_core::chat::types::HarnessCommand::Shutdown) {
            Ok(()) => self.discarding_unconfirmed_launch = true,
            Err(error) => self.show_notice(format!("Discard Claude launch: {error}"), cx),
        }
    }

    fn retry_legacy_resume(&mut self, cx: &mut Context<Self>) {
        self.detach_remote_runtime();
        self.shutdown_runtime(cx);
        self.attach_running_remote(cx);
    }

    #[cfg(test)]
    pub(crate) fn test_conversation_reset(&mut self, cx: &mut Context<Self>) {
        let source = self.controller.source.clone();
        self.receive_runtime_event(
            &source,
            RuntimeEvent::Harness(HarnessEvent::ConversationReset { trigger: None }),
            cx,
        );
    }
    pub(crate) fn receive_runtime_event(
        &mut self,
        source: &RuntimeStamp,
        event: RuntimeEvent,
        cx: &mut Context<Self>,
    ) {
        if !self
            .controller
            .adapter
            .state()
            .accepts_stream(source, &self.controller.target)
        {
            return;
        }
        if let RuntimeEvent::Harness(HarnessEvent::ExternalRuns(runs)) = event {
            if self.external_runs_visible {
                self.view
                    .update(cx, |view, cx| view.set_external_runs(runs, cx));
            } else {
                self.pending_external_runs
                    .extend(runs.into_iter().map(|run| (run.key.clone(), run)));
            }
            return;
        }
        if let RuntimeEvent::Harness(HarnessEvent::FreshStartState(status)) = event {
            if self.is_agent_local() {
                if let Some(id) = status.replacement_session.as_ref()
                    && self.saved.session_id.as_ref() != Some(id)
                {
                    if let Err(error) = self.confirm_provider_id(id, cx) {
                        self.show_notice(format!("Restore fresh start: {error:#}"), cx);
                    } else {
                        self.saved.session_id = Some(id.clone());
                        self.controller.adapter.bind_session(Some(id.clone()));
                        self.reload_remote_history(false, cx);
                    }
                }

                if self.external_runs_visible {
                    self.view
                        .update(cx, |view, cx| view.set_fresh_start(status, cx));
                } else {
                    self.pending_fresh_start = Some(status);
                }
            }
            return;
        }
        if let RuntimeEvent::Harness(HarnessEvent::CheckoutContext(context)) = event {
            if self.checkout_context.as_ref() != Some(&context) {
                self.checkout_context = Some(context);
                self.publish_checkout_context(cx);
            }
            return;
        }
        if let RuntimeEvent::Harness(HarnessEvent::RemoteChatRegistered { chat_id }) = &event {
            #[cfg(unix)]
            if self
                .controller
                .runtime
                .as_ref()
                .is_some_and(|runtime| runtime._preview_agent.is_some())
            {
                // The agent admitted this draft. Its provider starts on the first prompt.
                self.controller.ready = true;
                self.view
                    .update(cx, |view, cx| view.set_read_only(None, cx));
                cx.notify();
                return;
            }
            self.saved_local_open = None;
            if std::mem::take(&mut self.rejected_agent_open) {
                self.resume_error = None;
                cx.notify();
            }
            self.agent_registered(chat_id, cx);
            return;
        }
        if let RuntimeEvent::Harness(HarnessEvent::RemoteChatOpenFailed { reason }) = &event {
            if let Some(SavedLocalOpen::Attaching(access)) = &self.saved_local_open {
                self.saved_local_open = Some(SavedLocalOpen::Failed(access.clone()));
            }
            self.failed_agent_open = Some(reason.clone());
            cx.notify();
            return;
        }
        if let RuntimeEvent::Harness(HarnessEvent::RemoteChatRecoveryRequired { reason }) = &event {
            if let Some(SavedLocalOpen::Attaching(access)) = &self.saved_local_open {
                self.saved_local_open = Some(SavedLocalOpen::Failed(access.clone()));
            }
            self.resume_error = Some(reason.clone());
            self.rejected_agent_open = true;
            cx.notify();
            return;
        }
        let history_gap = matches!(
            &event,
            RuntimeEvent::Harness(HarnessEvent::RemoteReconnected {
                history_gap: true,
                ..
            })
        );
        let exited = matches!(
            &event,
            RuntimeEvent::Harness(HarnessEvent::ProcessExited { .. })
        );
        let turn_ended = matches!(
            &event,
            RuntimeEvent::Harness(HarnessEvent::TurnCompleted { .. })
        );
        if let Some(applied) = self
            .guidelines_status
            .as_ref()
            .and_then(|status| status.try_recv().ok())
        {
            self.view
                .update(cx, |view, cx| view.set_guidelines_status(applied, cx));
        }
        if self.controller.live {
            if self.receive_acp_event(&event, cx) {
                return;
            }
            if matches!(
                &event,
                RuntimeEvent::Harness(HarnessEvent::TurnStarted { .. })
            ) {
                self.awaiting_resume = false;
            }
            if let RuntimeEvent::Harness(
                HarnessEvent::TurnStarted {
                    session_id: Some(id),
                    ..
                }
                | HarnessEvent::FreshStartDivider { session_id: id, .. },
            ) = &event
                && let Err(error) = self.confirm_provider_id(id, cx)
            {
                self.shutdown_runtime(cx);
                self.resume_failed(format!("Cannot resume Claude: {error:#}"), cx);
                return;
            }
        }
        if matches!(
            &event,
            RuntimeEvent::Harness(
                HarnessEvent::ConversationReset { .. } | HarnessEvent::FreshStartDivider { .. }
            )
        ) {
            self.revoke_app_caller(cx);
        }
        #[cfg(test)]
        let attention_event = match &event {
            RuntimeEvent::Harness(
                event @ (HarnessEvent::RuntimeRequest { .. }
                | HarnessEvent::RuntimeRequestResolved { .. }
                | HarnessEvent::TurnCompleted { .. }
                | HarnessEvent::Error(_)),
            ) => Some(event.clone()),
            _ => None,
        };
        let previous_settings = self.controller.adapter.state().acknowledged.clone();
        let update = match event {
            RuntimeEvent::Harness(HarnessEvent::HistoryReplayed { entries }) => {
                if self
                    .controller
                    .adapter
                    .state()
                    .history_ticket(
                        self.controller.target.clone(),
                        self.controller.config.backend(),
                    )
                    .is_none()
                {
                    // The replacement runtime's history covers the old timeline.
                    // Keep the old projection until that history arrives.
                    self.pending.push(self.controller.adapter.reset_history());
                    let _ = self.controller.adapter.begin_history(
                        self.controller.target.clone(),
                        self.controller.config.clone(),
                    );
                }
                let delegations = self.history_delegations(cx);
                self.controller
                    .apply_acp_history(source, entries, &delegations)
            }
            event => self.controller.apply_runtime_outcome(source, event),
        };
        if let Some(update) = update {
            if let Some(change) = update
                .event
                .as_ref()
                .and_then(|effect| effect.settings_changed.clone())
            {
                self.remember_choice(change, cx);
            }
            self.queue_runtime_update(update);
            #[cfg(test)]
            if let Some(event) = &attention_event {
                self.notification_attention.event(
                    event,
                    self.controller.adapter.state().has_pending_requests(),
                );
            }
            self.changed(cx);
        }
        if self.controller.live
            && self
                .live_tab
                .as_ref()
                .is_some_and(|tab| tab.tab.chat_session_id.is_some())
            && self.controller.adapter.state().acknowledged != previous_settings
            && let Err(error) = self.persist_live_tab(cx)
        {
            self.view.update(cx, |view, cx| {
                view.set_status_error(format!("Save Claude settings: {error:#}"), cx)
            });
        }
        if history_gap {
            self.reload_remote_history(false, cx);
        }
        if turn_ended {
            self.refresh_checkout_head(cx);
            cx.emit(TurnEnded);
        }
        if exited {
            let at_ms = chrono::Utc::now().timestamp_millis();
            if self.external_runs_visible {
                self.view
                    .update(cx, |view, cx| view.finish_external_runs(at_ms, cx));
            } else {
                self.hidden_external_runs_exit.get_or_insert(at_ms);
                for run in self.pending_external_runs.values_mut() {
                    run.finish(at_ms);
                }
            }
            if std::mem::take(&mut self.discarding_unconfirmed_launch) {
                self.resume_error = None;
                self.rejected_agent_open = false;
                self.show_notice("Unconfirmed Claude launch discarded".into(), cx);
            }
            if self.is_agent_local()
                && self.saved.session_id.is_none()
                && self.resume_error.is_none()
                && let Some(tab) = self.live_tab.as_mut()
                && tab.tab.extra.remove(crate::local_agent::CHAT_ID).is_some()
                && let Err(error) = self.persist_live_tab(cx)
            {
                self.show_notice(format!("Save cleared Claude launch: {error:#}"), cx);
            }
            self.shutdown_runtime(cx);
            if matches!(
                self.controller.config.backend(),
                gitterm_core::chat::types::AgentBackend::Acp(_)
            ) {
                self.history_loading = false;
                if let Some(error) = self.resume_error.clone() {
                    self.acp_open_failed(error, cx);
                }
                return;
            }
            self.awaiting_resume = false;
            let stopped = (!self.controller.live && self.remote.is_none())
                .then(|| "Claude preview stopped".into());
            self.view
                .update(cx, |view, cx| view.set_read_only(stopped, cx));
            self.retry_visible_local_open(cx);
        }
    }
    fn queue_runtime_update(&mut self, update: Update) {
        use gitterm_gpui_chat::adapter::Presentation::Append;
        if self.controller.live
            && self.controller.config.backend() == gitterm_core::chat::types::AgentBackend::Claude
            && update.receipts.is_empty()
            && let (Some(Append(previous)), Some(Append(next))) = (
                self.pending
                    .last_mut()
                    .and_then(|pending| pending.presentation.as_mut()),
                update.presentation.as_ref(),
            )
        {
            match (previous.as_mut_slice(), next.as_slice()) {
                (
                    [AgentEvent::Harness(HarnessEvent::TextDelta(previous))],
                    [AgentEvent::Harness(HarnessEvent::TextDelta(next))],
                )
                | (
                    [AgentEvent::Harness(HarnessEvent::ThinkingDelta(previous))],
                    [AgentEvent::Harness(HarnessEvent::ThinkingDelta(next))],
                ) => {
                    previous.push_str(next);
                    return;
                }
                _ => {}
            }
        }
        self.pending.push(update);
    }
    #[cfg(test)]
    fn install_runtime(
        &mut self,
        runtime: OwnedRuntime,
        events: tokio::sync::mpsc::UnboundedReceiver<RuntimeEvent>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.attach_runtime(runtime, events, cx);
    }
    fn attach_runtime(
        &mut self,
        runtime: OwnedRuntime,
        mut events: tokio::sync::mpsc::UnboundedReceiver<RuntimeEvent>,
        cx: &mut Context<Self>,
    ) {
        #[cfg(unix)]
        let waiting_for_preview = runtime._preview_agent.is_some();
        #[cfg(not(unix))]
        let waiting_for_preview = false;
        self.controller.runtime = Some(runtime);
        self.controller.just_spawned = self.controller.live;
        if self.controller.remote
            || (self.controller.live
                && self.controller.config.backend()
                    == gitterm_core::chat::types::AgentBackend::Claude)
        {
            self.controller.ready = false;
            self.controller.source = self
                .controller
                .adapter
                .begin_runtime(self.controller.target.clone());
            self.controller.correlations.clear();
            if let Some(launch) = &self.deferred_live {
                self.controller.seed_launch(&launch.settings.borrow());
            }
        }
        let source = self.controller.source.clone();
        self.awaiting_resume = self.controller.live && self.saved.session_id.is_some();
        let batch_size = if self.controller.live
            && self.controller.config.backend() == gitterm_core::chat::types::AgentBackend::Claude
        {
            64
        } else {
            1
        };
        cx.spawn(async move |pane, cx| {
            let mut batch = Vec::with_capacity(batch_size);
            while events.recv_many(&mut batch, batch_size).await != 0 {
                let full_batch = batch_size > 1 && batch.len() == batch_size;
                if batch_size == 1
                    && matches!(
                        batch.first(),
                        Some(RuntimeEvent::Harness(HarnessEvent::HistoryReplayed { .. }))
                    )
                {
                    let RuntimeEvent::Harness(HarnessEvent::HistoryReplayed { entries }) =
                        batch.pop().expect("one replay event")
                    else {
                        unreachable!();
                    };
                    let Ok(delegations) = pane.update(cx, |pane, cx| pane.history_delegations(cx))
                    else {
                        break;
                    };
                    let replay = cx
                        .background_executor()
                        .spawn(async move { acp::build_acp_replay(entries, &delegations) })
                        .await;
                    if pane
                        .update(cx, |pane, cx| {
                            if pane.controller.source != source {
                                return;
                            }
                            if !pane.history_loading && pane.saved.session_id.is_some() {
                                let _ = pane.controller.adapter.begin_history(
                                    pane.controller.target.clone(),
                                    pane.controller.config.clone(),
                                );
                            }
                            pane.history_loading = false;
                            if let Some(update) =
                                pane.controller.complete_acp_replay(&source, replay)
                            {
                                pane.saved.records.clear();
                                pane.pending.push(update);
                                pane.changed(cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                if pane
                    .update(cx, |pane, cx| {
                        #[cfg(test)]
                        let started = std::time::Instant::now();
                        for event in batch.drain(..) {
                            pane.receive_runtime_event(&source, event, cx);
                        }
                        #[cfg(test)]
                        crate::typing_redraw_tests::RUNTIME_APPLY_TIME.with(|duration| {
                            if let Some(elapsed) = duration.get() {
                                duration.set(Some(elapsed + started.elapsed()));
                            }
                        });
                    })
                    .is_err()
                {
                    break;
                }
                if full_batch {
                    tokio::task::yield_now().await;
                }
            }
            let _ = pane.update(cx, |pane, cx| {
                if pane.controller.source == source {
                    pane.shutdown_runtime(cx);
                }
            });
        })
        .detach();
        if !waiting_for_preview && self.acp_read_only.is_none() {
            let view = self.view.clone();
            cx.defer(move |cx| view.update(cx, |view, cx| view.set_read_only(None, cx)));
        }
    }
}

#[cfg(test)]
impl ChatPane {
    pub(crate) fn runtime_source(&self) -> RuntimeStamp {
        self.controller.source.clone()
    }
    /// Starts this pane's runtime on the fake Claude `program` in the pane's
    /// folder, through the fixture provider's probe and launch.
    pub(crate) fn start_fake_runtime(
        &mut self,
        preview: Arc<gitterm_core::preview::Preview>,
        program: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let provider = Arc::new(Provider::fixture(preview, program)?);
        let started = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(provider.fake_start(self.saved.cwd.clone(), vec![]))?;
        let (runtime, events) = started.context("the fake Claude reported no sign-in")?;
        self.install_runtime(runtime, events, window, cx);
        Ok(())
    }
    pub(crate) fn live_claude_event_fixture(
        &mut self,
        cx: &mut Context<Self>,
    ) -> tokio::sync::mpsc::UnboundedSender<RuntimeEvent> {
        self.controller.live = true;
        self.controller.remote = true;
        let target = self.controller.target.clone();
        let config = self.controller.config.clone();
        let adapter = &mut self.controller.adapter;
        adapter.bind_session(Some("live-event-budget".into()));
        let (ticket, _) = adapter
            .begin_history(target.clone(), config.clone())
            .unwrap();
        let history = (0..10_000)
            .map(|_| AgentEvent::user_prompt("fixture history"))
            .collect();
        let update = adapter
            .complete_history(&ticket, &target, config.backend(), Ok(history))
            .unwrap()
            .unwrap();
        self.pending.push(update);
        self.changed(cx);
        let (commands, _) = tokio::sync::mpsc::unbounded_channel();
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.attach_runtime(
            OwnedRuntime {
                session: Session::from_port(commands, false),
                _lease: None,
                _conversation: None,
                #[cfg(unix)]
                _preview_agent: None,
            },
            receiver,
            cx,
        );
        events
    }

    /// The provider acknowledged the launch.
    pub(crate) fn runtime_ready(&self) -> bool {
        self.controller.ready
    }
    /// The user turns this chat recorded, in order.
    pub(crate) fn user_prompts(&self) -> Vec<String> {
        self.project_records()
            .into_iter()
            .filter_map(|record| match &record.entry {
                Entry::UserPrompt(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}

pub(crate) fn saved_history_config<'a>(
    workspaces: &'a [gitterm_core::workspace_config::WorkspaceConfig],
    session_id: Option<&str>,
) -> Option<&'a gitterm_core::chat::types::AgentBackendConfig> {
    let session_id = session_id?;
    workspaces
        .iter()
        .flat_map(|workspace| &workspace.tabs)
        .find(|tab| tab.chat_session_id.as_deref() == Some(session_id))?
        .agent_config
        .as_ref()
}

#[cfg(test)]
mod history_projection_tests {
    use super::*;

    #[test]
    fn saved_chips_match_conversation_identity_instead_of_checkout() {
        let workspaces = serde_json::from_value::<Vec<gitterm_core::workspace_config::WorkspaceConfig>>(serde_json::json!([
            {"name":"Work", "abbrev":"W", "dir":"/fixture", "color":"green", "tabs":[
                {"dir":"/fixture", "chat_session_id":"other", "agent_config":{"backend":"claude", "model":"sonnet"}},
                {"dir":"/fixture", "chat_session_id":"saved", "agent_config":{"backend":"claude", "model":"opus", "permission_mode":"auto", "effort":"high"}}
            ]}
        ])).unwrap();
        let config = saved_history_config(&workspaces, Some("saved")).unwrap();
        assert_eq!(config.chat_model(), Some("opus"));
        assert_eq!(config.chat_effort(), Some("high"));
        assert!(
            matches!(config, gitterm_core::chat::types::AgentBackendConfig::Claude { permission_mode: Some(mode), .. } if mode == "auto")
        );
        assert!(saved_history_config(&workspaces, Some("missing")).is_none());
        assert!(saved_history_config(&workspaces, None).is_none());
    }
}
impl Drop for ChatPane {
    fn drop(&mut self) {
        // GPUI releases the last window's panes before its deferred quit callback.
        // Only explicit close/Stop/Done sends a remote Shutdown.
        self.detach_remote_runtime();
        self.enqueue_shutdown();
    }
}
impl gpui::Focusable for ChatPane {
    fn focus_handle(&self, cx: &gpui::App) -> gpui::FocusHandle {
        self.view.focus_handle(cx)
    }
}

/// The lease travels with the runtime into the completion queue. It is released
/// only after completed() has joined the session thread, including cleanup.
struct OwnedRuntime {
    session: Session,
    #[cfg(test)]
    _lease: Option<Arc<lease::ProviderLease>>,
    _conversation: Option<Arc<provider::ConversationClaim>>,
    #[cfg(unix)]
    _preview_agent: Option<Box<preview_agent::ParentLink>>,
}
impl std::ops::Deref for OwnedRuntime {
    type Target = Session;
    fn deref(&self) -> &Session {
        &self.session
    }
}
impl std::ops::DerefMut for OwnedRuntime {
    fn deref_mut(&mut self) -> &mut Session {
        &mut self.session
    }
}
#[cfg(test)]
impl From<Session> for OwnedRuntime {
    fn from(session: Session) -> Self {
        Self {
            session,
            _lease: None,
            _conversation: None,
            #[cfg(unix)]
            _preview_agent: None,
        }
    }
}

/// The application retains completion ownership after a pane is closed. Quit
/// drains synchronously before GPUI starts its 200 ms future timeout, as the
/// existing preview disk queue does. Ordinary close callbacks only enqueue.
pub(crate) struct RuntimeShutdown {
    sender: std::sync::mpsc::Sender<ShutdownCommand>,
    maintenance: gitterm_core::shutdown::Operations,
    maintenance_cancel: tokio::sync::watch::Sender<bool>,
    snapshot_actions:
        Arc<std::sync::Mutex<Vec<gitterm_core::remote::protocol::v6::SnapshotMaintenanceAction>>>,
}
type ShutdownJob = Box<dyn FnOnce() -> std::result::Result<(), String> + Send>;
struct SnapshotControl {
    closed: tokio::sync::watch::Receiver<bool>,
    #[cfg(test)]
    cancelled: Arc<dyn Fn() -> bool + Send + Sync>,
}
type SnapshotJob = Box<dyn FnOnce(SnapshotControl) -> std::result::Result<(), String> + Send>;

enum ShutdownCommand {
    SnapshotMaintenance(SnapshotJob),
    Session(OwnedRuntime),
    StopRemote(Box<remote::PendingStop>),
    StopAcp(ShutdownJob),
    Persist(
        gitterm_core::desktop_store::Receipt<()>,
        std::sync::mpsc::Sender<std::result::Result<(), String>>,
    ),
    PersistAcp(
        gitterm_core::desktop_store::Receipt<crate::workspace_config::LiveWorkspaceSaved>,
        tokio::sync::oneshot::Sender<Result<crate::workspace_config::LiveWorkspaceSaved, String>>,
    ),
    #[cfg(test)]
    Wait(std::sync::mpsc::Receiver<()>),
    Drain(std::sync::mpsc::SyncSender<std::result::Result<(), String>>),
}
impl RuntimeShutdown {
    pub fn new() -> Arc<Self> {
        Self::new_with_spawn(|job| {
            std::thread::Builder::new()
                .name("preview-chat-shutdown".into())
                .spawn(job)
        })
    }
    fn new_with_spawn(
        start: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> Arc<Self> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let maintenance = gitterm_core::shutdown::Operations::default();
        let periodic = maintenance.clone();
        let (maintenance_cancel, maintenance_closed) = tokio::sync::watch::channel(false);
        let started = start(Box::new(move || {
            let executor = match tokio::runtime::Builder::new_current_thread().build() {
                Ok(executor) => executor,
                Err(error) => {
                    eprintln!("Create preview chat shutdown executor: {error}");
                    return;
                }
            };
            let mut errors = Vec::new();
            while let Ok(command) = receiver.recv() {
                match command {
                    ShutdownCommand::SnapshotMaintenance(job) => {
                        if periodic.started() {
                            continue;
                        }
                        #[cfg(test)]
                        let cancelled = periodic.clone();
                        let control = SnapshotControl {
                            closed: maintenance_closed.clone(),
                            #[cfg(test)]
                            cancelled: Arc::new(move || cancelled.started()),
                        };
                        let (send, receive) = std::sync::mpsc::sync_channel(1);
                        let started = std::thread::Builder::new()
                            .name("chat-snapshot-maintenance".into())
                            .spawn(move || {
                                if let Err(error) = job(control) {
                                    eprintln!("[turns] cleanup failed: {error}");
                                }
                                let _ = send.send(());
                            });
                        if let Err(error) = started {
                            eprintln!("[turns] start cleanup: {error}");
                        } else {
                            // Iced drops periodic jobs from its quit barrier.
                            // Let an in-flight git child drain under core's
                            // store lock, without blocking required saves.
                            while !periodic.started() {
                                match receive.recv_timeout(std::time::Duration::from_millis(10)) {
                                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                                    _ => break,
                                }
                            }
                        }
                    }
                    ShutdownCommand::StopRemote(stop) => {
                        if let Err(error) = stop.run(&executor) {
                            let error = format!("Stop restoring remote chat: {error:#}");
                            eprintln!("{error}");
                            errors.push(error);
                        }
                    }
                    ShutdownCommand::StopAcp(stop) => {
                        if let Err(error) = stop() {
                            eprintln!("Stop ACP chat: {error}");
                            errors.push(error);
                        }
                    }
                    ShutdownCommand::Session(mut session) => {
                        if let Err(error) = executor.block_on(session.completed()) {
                            eprintln!("Reap preview Claude: {error}");
                            errors.push(error);
                        }
                        #[cfg(unix)]
                        if let Some(agent) = session._preview_agent.take()
                            && let Err(error) = agent.join()
                        {
                            errors.push(error);
                        }
                    }
                    ShutdownCommand::Persist(receipt, reply) => {
                        let result = receipt
                            .wait()
                            .map_err(|error| format!("Save confirmed Claude session: {error:#}"));
                        if let Err(error) = &result {
                            errors.push(error.clone());
                        }
                        let _ = reply.send(result);
                    }
                    ShutdownCommand::PersistAcp(receipt, reply) => {
                        let result = crate::workspace_config::LiveWorkspaceSaved::wait(receipt);
                        if let Err(error) = &result {
                            errors.push(error.clone());
                        }
                        let _ = reply.send(result);
                    }
                    #[cfg(test)]
                    ShutdownCommand::Wait(gate) => {
                        let _ = gate.recv();
                    }
                    ShutdownCommand::Drain(reply) => {
                        let result = if errors.is_empty() {
                            Ok(())
                        } else {
                            Err(std::mem::take(&mut errors).join("; "))
                        };
                        let _ = reply.send(result);
                    }
                }
            }
        }));
        if let Err(error) = started {
            eprintln!("Create preview chat shutdown thread: {error}");
        }
        Arc::new(Self {
            sender,
            maintenance,
            maintenance_cancel,
            snapshot_actions: Default::default(),
        })
    }
    pub(crate) fn begin_quit(&self) {
        self.maintenance_cancel.send_replace(true);
        self.maintenance.begin(crate::lifetime::DRAIN_TIMEOUT);
    }
    fn enqueue(&self, mut session: OwnedRuntime) -> std::result::Result<(), OwnedRuntime> {
        #[cfg(unix)]
        if let Some(agent) = &mut session._preview_agent {
            agent.stop();
            session.request_shutdown();
        }
        // Preview has no persistent recorder, and uses this token to cancel
        // its auth gate. Live quit/Park-Stop must retain snapshots instead.
        #[cfg(test)]
        if session._lease.is_some() {
            session.close_turn_snapshots();
        }
        let _ = session.send(gitterm_core::chat::types::HarnessCommand::Shutdown);
        self.sender
            .send(ShutdownCommand::Session(session))
            .map_err(|error| match error.0 {
                ShutdownCommand::Session(session) => session,
                ShutdownCommand::SnapshotMaintenance(_)
                | ShutdownCommand::Drain(_)
                | ShutdownCommand::Persist(..)
                | ShutdownCommand::PersistAcp(..)
                | ShutdownCommand::StopRemote(_)
                | ShutdownCommand::StopAcp(_) => unreachable!(),
                #[cfg(test)]
                ShutdownCommand::Wait(_) => unreachable!(),
            })
    }
    pub(crate) fn drain(&self) -> Result<()> {
        use anyhow::Context as _;
        let (reply, result) = std::sync::mpsc::sync_channel(1);
        self.sender
            .send(ShutdownCommand::Drain(reply))
            .map_err(|_| anyhow::anyhow!("preview chat shutdown queue stopped"))?;
        result
            .recv_timeout(crate::lifetime::DRAIN_TIMEOUT)
            .context("shutdown phase chat-runtime: timeout or drain stopped")?
            .map_err(anyhow::Error::msg)
    }
}
impl Drop for RuntimeShutdown {
    fn drop(&mut self) {
        if let Err(error) = self.drain() {
            eprintln!("Drain preview Claude runtimes: {error:#}");
        }
    }
}

impl Render for ChatPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.set_chat_visible(true, cx);
        if let Some(status) = self.pending_fresh_start.take() {
            self.view
                .update(cx, |view, cx| view.set_fresh_start(status, cx));
        }
        if self.is_live_acp() && self.history_loading && self.controller.runtime.is_none() {
            let pane = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = pane.update(cx, |pane, cx| pane.load_acp_history(cx));
            });
        }
        self.view.update(cx, |view, cx| {
            view.set_appearance(crate::theme::chat_appearance(cx), cx);
            view.set_width(crate::theme::chat_width(cx), cx);
            let rejection = self
                .resume_error
                .as_deref()
                .filter(|_| self.rejected_agent_open);
            view.reject_unopened_draft(rejection, window, cx);
            if let Some(reason) = self.failed_agent_open.take() {
                view.restore_unopened_draft(&reason, window, cx);
            }
        });
        if let Some(remote) = &self.remote {
            self.view.update(cx, |view, _| {
                view.set_remote_checkout(
                    remote.agent.name.clone(),
                    self.saved.cwd.display().to_string(),
                )
            });
        }
        let updates = std::mem::take(&mut self.pending);
        let replayed = updates.iter().any(|update| {
            matches!(
                update.presentation,
                Some(gitterm_gpui_chat::adapter::Presentation::Replay)
            )
        });
        if !updates.is_empty() {
            self.view.update(cx, |view, cx| {
                view.present_all(
                    &self.controller.source,
                    self.controller.adapter.state(),
                    updates,
                    window,
                    cx,
                )
            });
        }
        if replayed {
            // Iced sends card records after replay; populate the restored anchors
            // even when the registry projection arrived before the history read.
            self.show_cards(cx);
        }
        div()
            .when(self.acp_read_only.is_some(), |pane| {
                pane.capture_any_mouse_down(cx.listener(
                    |pane, event: &gpui::MouseDownEvent, _, cx| {
                        if event.button == gpui::MouseButton::Left {
                            pane.reopen_acp_history(cx);
                        }
                    },
                ))
            })
            .on_action(
                cx.listener(|pane, _: &crate::app_menus::Escape, window, cx| {
                    if !pane
                        .view
                        .update(cx, |view, cx| view.dismiss_review(window, cx))
                    {
                        cx.propagate();
                    }
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .children(self.is_agent_local().then(|| {
                div().flex().justify_end().p_1().child(
                    gpui_component::button::Button::new("stop-agent-chat")
                        .label("Stop chat")
                        .on_click(cx.listener(|pane, _, _, cx| {
                            if pane.is_live_acp() {
                                pane.stop_runtime(cx);
                            } else {
                                pane.stop_agent_chat(cx);
                            }
                        })),
                )
            }))
            .child(div().flex_1().min_h_0().child(self.view.clone()))
            .children(self.resume_error.as_deref().map(|reason| {
                div()
                    .id("resume-failure-recovery")
                    .debug_selector(|| "resume-failure-recovery".into())
                    .p_2()
                    .child(match (reason, legacy_resume_retry_label(reason)) {
                        (gitterm_core::harness::remote_chat::UNCONFIRMED_LAUNCH, _) => {
                            gpui_component::button::Button::new("discard-unconfirmed-launch")
                                .label("Discard unconfirmed launch")
                                .on_click(
                                    cx.listener(|pane, _, _, cx| {
                                        pane.discard_unconfirmed_launch(cx)
                                    }),
                                )
                        }
                        (_, Some(label)) => {
                            gpui_component::button::Button::new("retry-legacy-resume")
                                .label(label)
                                .on_click(
                                    cx.listener(|pane, _, _, cx| pane.retry_legacy_resume(cx)),
                                )
                        }
                        _ => gpui_component::button::Button::new("start-fresh-chat")
                            .debug_selector(|| "start-fresh-chat".into())
                            .label("Start a fresh chat here")
                            .on_click(cx.listener(|pane, _, _, cx| pane.fresh_chat(cx))),
                    })
            }))
    }
}
fn legacy_resume_retry_label(reason: &str) -> Option<&'static str> {
    use gitterm_core::harness::remote_chat::{ICED_PROBE_FAILED, ICED_RESUME_BLOCKED};
    match reason {
        ICED_RESUME_BLOCKED => Some("Retry after closing Iced"),
        ICED_PROBE_FAILED => Some("Retry"),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn iced_probe_failures_have_the_legacy_resume_retry_action() {
    use gitterm_core::harness::remote_chat::{ICED_PROBE_FAILED, ICED_RESUME_BLOCKED};
    assert_eq!(legacy_resume_retry_label(ICED_PROBE_FAILED), Some("Retry"));
    assert_eq!(
        legacy_resume_retry_label(ICED_RESUME_BLOCKED),
        Some("Retry after closing Iced")
    );
    assert_eq!(legacy_resume_retry_label("other resume error"), None);
}

fn dismiss_gate(live: bool) -> gitterm_gpui_chat::interactions::DismissGate {
    Rc::new(move |request, cx| {
        if live {
            return gitterm_core::preview::service::preview_notice(&request.label);
        }
        dismiss_notice(
            crate::task_panel::host(cx).map(|host| host.services()),
            request,
        )
    })
}

/// Iced `delegation_dismiss` runs `Intent::Dismiss`: abort a live run, then
/// persist the dismissal. The host's `ServiceContext` decides each effect;
/// the preview denies both, so nothing is stopped or written. The notice
/// keeps the button's label, as before. Without a host it is the same notice.
// shortcut: an allowed effect is reported, not run; B9–B11 add the executor.
pub(crate) fn dismiss_notice(
    services: Option<&gitterm_core::preview::service::ServiceContext>,
    request: &gitterm_gpui_chat::interactions::DismissRequest,
) -> String {
    use gitterm_core::delegation_state::Effect;
    use gitterm_gpui_chat::interactions::preview_notice;
    let Some(services) = services else {
        return preview_notice(&request.label);
    };
    let abort = request.active.then(|| Effect::Abort(request.id.clone()));
    let persist = Effect::PersistDismiss {
        id: request.id.clone(),
        cancel: request.active,
    };
    if abort
        .iter()
        .chain([&persist])
        .any(|effect| services.delegation_effect(effect, None).is_err())
    {
        preview_notice(&request.label)
    } else {
        format!("{} · not wired in the GPUI preview", request.label)
    }
}

/// The running preview task host's task and browser servers for a chat
/// attributed to `caller`. Both gate every call server-side. Without a host
/// the chat launches with no MCP server, and the first such launch says why.
#[cfg(test)]
fn mcp_servers(
    caller: &str,
    cx: &gpui::App,
) -> Vec<gitterm_core::harness::claude::ClaudeMcpServer> {
    let servers = cx
        .try_global::<crate::task_host::GpuiTaskHost>()
        .map_or_else(Vec::new, |host| host.0.read(cx).claude_mcp_servers(caller));
    if servers.is_empty() {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            eprintln!(
                "Claude preview chats launch without task or browser tools: the preview task host is not running (see its startup error)"
            )
        });
    }
    servers
}
pub(crate) fn initial_live_config(cx: &gpui::App) -> gitterm_core::chat::types::AgentBackendConfig {
    let settings = controls::new_chat_selection(cx);
    gitterm_core::chat::types::AgentBackendConfig::Claude {
        model: settings.model,
        permission_mode: Some(settings.permission_mode),
        effort: settings.effort,
    }
}

fn live_config(
    cwd: PathBuf,
    settings: &gitterm_gpui_chat::composer::LaunchSettings,
    mcp_servers: Vec<gitterm_core::harness::claude::ClaudeMcpServer>,
    chrome: bool,
) -> gitterm_core::harness::claude::ClaudeSessionConfig {
    // Match Iced's AgentSession::claude_session_config default-model policy.
    gitterm_core::harness::claude::ClaudeSessionConfig {
        cwd,
        model: (!settings.model.trim().is_empty() && settings.model.trim() != "default")
            .then(|| settings.model.trim().to_owned()),
        permission_mode: settings.permission_mode.clone(),
        effort: settings.effort.clone(),
        resume: None,
        wire_log_dir: None,
        snapshot_facts_dir: None,
        mcp_servers,
        chrome,
        guidelines_file: None,
        guidelines_content: None,
    }
}

fn live_mcp_servers(
    services: &gitterm_core::preview::service::ServiceContext,
    caller: &str,
    host: Option<&crate::task_host::TaskHostOwner>,
    issue_authority: bool,
    cx: &gpui::App,
) -> Result<Vec<gitterm_core::harness::claude::ClaudeMcpServer>> {
    let host = match host {
        Some(host) => host,
        None => cx
            .try_global::<crate::task_host::GpuiTaskHost>()
            .context("Live Claude requires the live task/browser host; it is unavailable")?
            .0
            .read(cx),
    };
    validate_live_host(services, host.host().services())?;
    anyhow::ensure!(
        host.chat_mcp_ready(),
        "Agent task/browser connection is starting or disconnected; retry when it reconnects"
    );
    let servers = if issue_authority {
        host.claude_mcp_servers(caller)
    } else {
        host.claude_mcp_tools(caller)
    };
    anyhow::ensure!(
        !host.is_shut_down(),
        "Live Claude task/browser host has shut down"
    );
    Ok(servers)
}
fn validate_live_host(
    services: &gitterm_core::preview::service::ServiceContext,
    actual: &gitterm_core::preview::service::ServiceContext,
) -> Result<()> {
    anyhow::ensure!(
        !services.is_preview()
            && !actual.is_preview()
            && services.state_root() == actual.state_root()
            && services.task_mcp().instance_id() == actual.task_mcp().instance_id()
            && services.task_mcp().token() == actual.task_mcp().token(),
        "Live Claude task/browser host does not match the installed production context"
    );
    Ok(())
}

/// Resolve only; neither --version nor any real CLI subcommand runs here.
/// A Finder/Dock launch gets a minimal PATH, so also search the install
/// folders Iced adds for terminal tabs (`src/harness/claude.rs` `extra_bin_dirs`).
#[cfg(test)]
fn find_claude(path: Option<std::ffi::OsString>, home: Option<PathBuf>) -> Result<PathBuf> {
    let mut dirs: Vec<PathBuf> = path
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if let Some(home) = home.filter(|home| home.is_absolute()) {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.into_iter()
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("claude"))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            anyhow::anyhow!("Claude executable not found in PATH or the usual install folders")
        })
}

#[cfg(test)]
mod appearance_tests {

    #[gpui::test]
    fn loaded_chat_font_is_independent_and_theme_refresh_retains_it(cx: &mut gpui::TestAppContext) {
        let _test_app = crate::test_app::Cleanup::new(cx);
        cx.update(gpui_component::init);
        cx.update(|cx| {
            let settings = crate::settings::FixtureSettings {
                theme: "light".into(),
                chat_font_size: 19.,
                ui_font_size: 12.,
                terminal_font_size: 17.,
                ..Default::default()
            };
            crate::theme::apply_settings(&settings, None, cx);
            assert_eq!(
                crate::theme::chat_appearance(cx),
                gitterm_gpui_chat::ChatAppearance {
                    light: true,
                    font_size: 19.
                }
            );
            crate::theme::apply(true, None, cx);
            assert_eq!(
                crate::theme::chat_appearance(cx),
                gitterm_gpui_chat::ChatAppearance {
                    light: false,
                    font_size: 19.
                }
            );
            let updated = crate::settings::FixtureSettings {
                chat_font_size: 22.,
                ..settings
            };
            crate::theme::apply_settings(&updated, None, cx);
            assert_eq!(crate::theme::chat_appearance(cx).font_size, 22.);
        });
    }
}

/// Starts the runtime. A folder refusal is reported alone: the sign-in hint
/// is only attached to failures where sign-in can be the cause.
#[cfg(test)]
fn start_runtime(
    provider: &Arc<Provider>,
    cwd: PathBuf,
    mcp_servers: Vec<gitterm_core::harness::claude::ClaudeMcpServer>,
) -> Result<(
    OwnedRuntime,
    tokio::sync::mpsc::UnboundedReceiver<gitterm_core::chat::runtime::RuntimeEvent>,
)> {
    provider.validate_workspace(&cwd)?;
    let command = provider.sign_in_command();
    provider.clone().start(cwd, mcp_servers).with_context(|| {
        format!("Sign in once with a personal Pro/Max account in the isolated root:\n{command}")
    })
}

#[test]
fn failed_chat_shutdown_thread_reports_queue_error() {
    let shutdown = RuntimeShutdown::new_with_spawn(|_| {
        Err(std::io::Error::other("fixture thread unavailable"))
    });
    assert!(
        shutdown
            .drain()
            .unwrap_err()
            .to_string()
            .contains("shutdown queue stopped")
    );
}
